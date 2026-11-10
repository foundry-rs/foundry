//! Pure transaction-sequence generation and mutation primitives.

use crate::{
    BasicTxDetails, FuzzFixtures,
    invariant::FuzzRunIdentifiedContracts,
    strategies::{
        FuzzState, TxGenerator, constrain_enum_value, generate_msg_value, mutate_param_value,
    },
};
use alloy_dyn_abi::{DynSolValue, JsonAbiExt, abi::AbiDecoderConfig};
use alloy_json_abi::Function;
use alloy_primitives::{U256, map::HashSet};
use eyre::{Result, eyre};
use foundry_config::{FuzzCorpusConfig, FuzzCorpusMutationWeights};
use itertools::Either;
use proptest::test_runner::TestRunner;
use rand::{
    Rng,
    distr::{Distribution, weighted::WeightedIndex},
};
use std::mem::replace;

/// A neutral borrowed view of one corpus entry.
#[derive(Clone, Copy)]
pub struct CorpusEntryView<'a> {
    transactions: &'a [BasicTxDetails],
    comparisons: &'a [CmpHints],
}

impl<'a> CorpusEntryView<'a> {
    pub fn new(transactions: &'a [BasicTxDetails], comparisons: &'a [CmpHints]) -> Result<Self> {
        if transactions.is_empty() {
            return Err(eyre!("corpus entry has no transactions"));
        }
        if comparisons.len() > transactions.len() {
            return Err(eyre!("corpus entry has more comparison sets than transactions"));
        }
        Ok(Self { transactions, comparisons })
    }
}

#[derive(Clone)]
enum SequenceMode {
    Stateless(Function),
    Invariant(FuzzRunIdentifiedContracts),
}

/// Generates initial sequences and their lazy continuations.
#[derive(Clone)]
pub struct SequenceGenerator {
    tx: TxGenerator,
    state: FuzzState,
    fixtures: FuzzFixtures,
    mode: SequenceMode,
    weights: FuzzCorpusMutationWeights,
    mutations: WeightedIndex<u32>,
    arg_mutations: Option<WeightedIndex<u32>>,
    fresh_weight: u32,
    payable_weight: u32,
    has_corpus_dir: bool,
}

/// An initial sequence and the generator used to lazily continue it.
pub struct SequencePlan {
    initial: InitialSequence,
    tx: TxGenerator,
    continuation: Continuation,
    source: Option<usize>,
}

/// How a [`SequencePlan`] continues past its first transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Continuation {
    /// A stateless sequence is a single transaction and never continues.
    Stateless,
    /// Every further transaction is freshly generated, as there is no corpus to follow.
    Fresh,
    /// Further transactions follow the initial sequence by depth until it runs out, each drawing
    /// a fresh transaction instead with a `fresh_weight` percent chance.
    Initial { fresh_weight: u32 },
}

#[allow(clippy::large_enum_variant, reason = "one value per run")]
enum InitialSequence {
    Single(BasicTxDetails),
    Multiple(Vec<BasicTxDetails>),
}

impl InitialSequence {
    pub fn into_first(self) -> BasicTxDetails {
        match self {
            Self::Single(tx) => tx,
            Self::Multiple(mut txs) => txs.remove(0),
        }
    }

    pub fn as_slice(&self) -> &[BasicTxDetails] {
        match self {
            Self::Single(tx) => std::slice::from_ref(tx),
            Self::Multiple(txs) => txs,
        }
    }
}

impl SequencePlan {
    pub fn initial(&self) -> &[BasicTxDetails] {
        self.initial.as_slice()
    }
    pub fn into_first(self) -> BasicTxDetails {
        self.initial.into_first()
    }
    pub const fn source(&self) -> Option<usize> {
        self.source
    }

    /// Replays an unmutated candidate before generating any continuation.
    pub fn replay(mut self, transactions: Vec<BasicTxDetails>) -> Result<Self> {
        if transactions.is_empty() {
            return Err(eyre!("replay sequence has no transactions"));
        }
        self.initial = InitialSequence::Multiple(transactions);
        if self.continuation != Continuation::Stateless {
            self.continuation = Continuation::Initial { fresh_weight: 0 };
        }
        self.source = None;
        Ok(self)
    }

    pub fn next(
        &self,
        runner: &mut TestRunner,
        discarded: bool,
        depth: usize,
    ) -> Result<BasicTxDetails> {
        match self.continuation {
            Continuation::Stateless => {
                Err(eyre!("stateless sequence is limited to one transaction"))
            }
            Continuation::Fresh => self.tx.next_tx(runner),
            Continuation::Initial { .. } if discarded => self.tx.next_tx(runner),
            Continuation::Initial { fresh_weight } => {
                let fresh = fresh_weight > 0 && runner.rng().random_ratio(fresh_weight, 100);
                if depth >= self.initial.as_slice().len() || fresh {
                    self.tx.next_tx(runner)
                } else {
                    Ok(self.initial.as_slice()[depth].clone())
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum MutationType {
    Splice,
    Repeat,
    Interleave,
    Prefix,
    Suffix,
    Abi,
    Cmp,
}

impl SequenceGenerator {
    pub fn stateless(
        tx: TxGenerator,
        state: FuzzState,
        function: Function,
        config: &FuzzCorpusConfig,
    ) -> Result<Self> {
        Self::stateless_with_fixtures(tx, state, FuzzFixtures::default(), function, config)
    }
    pub fn stateless_with_fixtures(
        tx: TxGenerator,
        state: FuzzState,
        fixtures: FuzzFixtures,
        function: Function,
        config: &FuzzCorpusConfig,
    ) -> Result<Self> {
        Self::new(tx, state, fixtures, SequenceMode::Stateless(function), config)
    }
    pub fn invariant(
        tx: TxGenerator,
        state: FuzzState,
        targets: FuzzRunIdentifiedContracts,
        config: &FuzzCorpusConfig,
    ) -> Result<Self> {
        Self::invariant_with_fixtures(tx, state, FuzzFixtures::default(), targets, config)
    }
    pub fn invariant_with_fixtures(
        tx: TxGenerator,
        state: FuzzState,
        fixtures: FuzzFixtures,
        targets: FuzzRunIdentifiedContracts,
        config: &FuzzCorpusConfig,
    ) -> Result<Self> {
        Self::new(tx, state, fixtures, SequenceMode::Invariant(targets), config)
    }
    fn new(
        tx: TxGenerator,
        state: FuzzState,
        fixtures: FuzzFixtures,
        mode: SequenceMode,
        config: &FuzzCorpusConfig,
    ) -> Result<Self> {
        let weights = config.mutation_weights.effective();
        if weights.total() > u64::from(u32::MAX) {
            return Err(eyre!(
                "effective mutation weights sum to {}, which exceeds the maximum supported total {}",
                weights.total(),
                u32::MAX
            ));
        }
        let all = [
            weights.mutation_weight_splice,
            weights.mutation_weight_repeat,
            weights.mutation_weight_interleave,
            weights.mutation_weight_prefix,
            weights.mutation_weight_suffix,
            weights.mutation_weight_abi,
            weights.mutation_weight_cmp,
        ];
        let mutations =
            WeightedIndex::new(all).map_err(|e| eyre!("invalid corpus mutation weights: {e}"))?;
        let arg_mutations = if weights.mutation_weight_abi == 0 && weights.mutation_weight_cmp == 0
        {
            None
        } else {
            Some(
                WeightedIndex::new([weights.mutation_weight_abi, weights.mutation_weight_cmp])
                    .map_err(|e| eyre!("invalid argument mutation weights: {e}"))?,
            )
        };
        Ok(Self {
            tx,
            state,
            fixtures,
            mode,
            weights,
            mutations,
            arg_mutations,
            fresh_weight: config.corpus_random_sequence_weight.min(100),
            payable_weight: config.payable_value_weight,
            has_corpus_dir: config.corpus_dir.is_some(),
        })
    }

    pub fn start<'a, F>(
        &self,
        runner: &mut TestRunner,
        corpus_len: usize,
        mut entry_at: F,
        coverage: bool,
    ) -> Result<SequencePlan>
    where
        F: FnMut(usize) -> Result<CorpusEntryView<'a>>,
    {
        let (initial, source) = match &self.mode {
            SequenceMode::Stateless(function) => {
                self.start_stateless(runner, corpus_len, &mut entry_at, coverage, function)?
            }
            SequenceMode::Invariant(targets) => {
                self.start_invariant(runner, corpus_len, &mut entry_at, coverage, targets)?
            }
        };
        Ok(SequencePlan { initial, tx: self.tx.clone(), continuation: self.continuation(), source })
    }

    /// How the sequences this generator starts continue past their first transaction.
    const fn continuation(&self) -> Continuation {
        match self.mode {
            SequenceMode::Stateless(_) => Continuation::Stateless,
            SequenceMode::Invariant(_) if self.has_corpus_dir => {
                Continuation::Initial { fresh_weight: self.fresh_weight }
            }
            SequenceMode::Invariant(_) => Continuation::Fresh,
        }
    }

    fn start_stateless<'a>(
        &self,
        runner: &mut TestRunner,
        corpus_len: usize,
        entry_at: &mut impl FnMut(usize) -> Result<CorpusEntryView<'a>>,
        coverage: bool,
        function: &Function,
    ) -> Result<(InitialSequence, Option<usize>)> {
        if !coverage
            || corpus_len == 0
            || (self.fresh_weight > 0 && runner.rng().random_ratio(self.fresh_weight, 100))
        {
            return Ok((InitialSequence::Single(self.tx.next_tx(runner)?), None));
        }
        let index = runner.rng().random_range(0..corpus_len);
        let entry = entry_at(index)?;
        let mut tx = entry.transactions[0].clone();
        let no_hints = CmpHints::default();
        let hints = entry.comparisons.first().unwrap_or(&no_hints);
        match self.arg_mutations.as_ref().map(|d| d.sample(runner.rng()) == 1) {
            Some(true)
                if !SequenceMutator::cmp_mutate(
                    &mut tx,
                    function,
                    hints,
                    runner,
                    &self.fixtures,
                )? && self.weights.mutation_weight_abi > 0
                    && !function.inputs.is_empty() =>
            {
                SequenceMutator::abi_mutate(
                    &mut tx,
                    function,
                    runner,
                    &self.state,
                    &self.fixtures,
                    self.payable_weight,
                )?
            }
            Some(true) => {}
            Some(false) if self.weights.mutation_weight_abi > 0 && !function.inputs.is_empty() => {
                SequenceMutator::abi_mutate(
                    &mut tx,
                    function,
                    runner,
                    &self.state,
                    &self.fixtures,
                    self.payable_weight,
                )?
            }
            Some(false) if self.weights.mutation_weight_cmp > 0 => {
                let _ =
                    SequenceMutator::cmp_mutate(&mut tx, function, hints, runner, &self.fixtures)?;
            }
            None => return Ok((InitialSequence::Single(self.tx.next_tx(runner)?), None)),
            _ => {}
        }
        Ok((InitialSequence::Single(tx), Some(index)))
    }

    fn start_invariant<'a>(
        &self,
        runner: &mut TestRunner,
        corpus_len: usize,
        entry_at: &mut impl FnMut(usize) -> Result<CorpusEntryView<'a>>,
        coverage: bool,
        targets: &FuzzRunIdentifiedContracts,
    ) -> Result<(InitialSequence, Option<usize>)> {
        if !coverage || corpus_len == 0 {
            return Ok((InitialSequence::Multiple(vec![self.tx.next_tx(runner)?]), None));
        }
        let kind = match self.mutations.sample(runner.rng()) {
            0 => MutationType::Splice,
            1 => MutationType::Repeat,
            2 => MutationType::Interleave,
            3 => MutationType::Prefix,
            4 => MutationType::Suffix,
            5 => MutationType::Abi,
            _ => MutationType::Cmp,
        };
        let a = runner.rng().random_range(0..corpus_len);
        let b = runner.rng().random_range(0..corpus_len);
        let primary = entry_at(a)?;
        let secondary = entry_at(b)?;
        let (mut seq, source) = match kind {
            MutationType::Splice => {
                (SequenceMutator::splice(primary.transactions, secondary.transactions, runner), a)
            }
            MutationType::Interleave => (
                SequenceMutator::interleave(primary.transactions, secondary.transactions, runner),
                a,
            ),
            MutationType::Repeat => {
                let i = if runner.rng().random() { a } else { b };
                let entry = if i == a { primary } else { secondary };
                (SequenceMutator::repeat(entry.transactions, runner), i)
            }
            MutationType::Prefix | MutationType::Suffix => {
                let i = if runner.rng().random() { a } else { b };
                let base = if i == a { primary.transactions } else { secondary.transactions };
                let len = if matches!(kind, MutationType::Prefix) {
                    runner.rng().random_range(0..=base.len())
                } else {
                    runner.rng().random_range(0..base.len())
                };
                let mut r = Vec::with_capacity(len);
                for _ in 0..len {
                    r.push(self.tx.next_tx(runner)?)
                }
                (
                    if matches!(kind, MutationType::Prefix) {
                        SequenceMutator::prefix(base, r)
                    } else {
                        SequenceMutator::suffix(base, r)
                    },
                    i,
                )
            }
            MutationType::Abi | MutationType::Cmp => {
                let i = if runner.rng().random() { a } else { b };
                let entry = if i == a { primary } else { secondary };
                let mut seq = entry.transactions.to_vec();
                let fallback = runner.rng().random_range(0..seq.len());
                if matches!(kind, MutationType::Abi) {
                    let tx = &mut seq[fallback];
                    if let (_, Some(f)) = targets.targets().fuzzed_artifacts(tx)
                        && !f.inputs.is_empty()
                    {
                        SequenceMutator::abi_mutate(
                            tx,
                            f,
                            runner,
                            &self.state,
                            &self.fixtures,
                            self.payable_weight,
                        )?;
                    }
                } else {
                    let candidates =
                        entry.comparisons.iter().enumerate().filter(|(_, h)| !h.is_empty());
                    let count = candidates.clone().count();
                    let mut mutated = false;
                    if count > 0 {
                        let start = runner.rng().random_range(0..count);
                        for (idx, h) in candidates.cycle().skip(start).take(count) {
                            let tx = &mut seq[idx];
                            if let (_, Some(f)) = targets.targets().fuzzed_artifacts(tx) {
                                mutated =
                                    SequenceMutator::cmp_mutate(tx, f, h, runner, &self.fixtures)?;
                                if mutated {
                                    break;
                                }
                            }
                        }
                    }
                    if !mutated && self.weights.mutation_weight_abi > 0 {
                        let tx = &mut seq[fallback];
                        if let (_, Some(f)) = targets.targets().fuzzed_artifacts(tx)
                            && !f.inputs.is_empty()
                        {
                            SequenceMutator::abi_mutate(
                                tx,
                                f,
                                runner,
                                &self.state,
                                &self.fixtures,
                                self.payable_weight,
                            )?
                        }
                    }
                }
                (seq, i)
            }
        };
        if seq.is_empty() {
            seq.push(self.tx.next_tx(runner)?)
        }
        Ok((InitialSequence::Multiple(seq), Some(source)))
    }
}

/// An EVM comparison observed while executing an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ComparisonHint {
    pub lhs: U256,
    pub rhs: U256,
}

impl ComparisonHint {
    /// Collects the distinct `hints` that a cmp mutation can apply to `calldata`, in first-seen
    /// order.
    ///
    /// Cmp mutations only rewrite the calldata stored with the hints, so other hints can never
    /// produce a mutation.
    ///
    /// This gives the same result as filtering with [`Self::applies_to`], but scans `calldata`
    /// once per operand width instead of once per hint and width.
    pub fn applicable(calldata: &[u8], hints: impl IntoIterator<Item = Self>) -> Vec<Self> {
        let mut seen = HashSet::<Self>::default();
        let hints = hints.into_iter().filter(|hint| seen.insert(*hint)).collect::<Vec<_>>();
        if hints.is_empty() {
            return hints;
        }
        let operands = hints
            .iter()
            .map(|hint| (hint.lhs.to_be_bytes::<32>(), hint.rhs.to_be_bytes::<32>()))
            .collect::<Vec<_>>();
        let found = CMP_WIDTHS.map(|width| {
            find_operands(
                calldata,
                operands.iter().flat_map(|(lhs, rhs)| {
                    let lhs = &lhs[32 - width..];
                    let rhs = &rhs[32 - width..];
                    (lhs != rhs).then_some([lhs, rhs]).into_iter().flatten()
                }),
            )
        });
        let mut applicable = hints
            .into_iter()
            .zip(&operands)
            .filter(|(_, (lhs, rhs))| {
                CMP_WIDTHS.iter().zip(&found).any(|(&width, found)| {
                    let lhs = &lhs[32 - width..];
                    let rhs = &rhs[32 - width..];
                    lhs != rhs && (found.contains(lhs) || found.contains(rhs))
                })
            })
            .map(|(hint, _)| hint)
            .collect::<Vec<_>>();
        // A corpus entry keeps the hints of each of its calls for the whole campaign.
        applicable.shrink_to_fit();
        applicable
    }

    /// Returns whether a cmp mutation can replace one of this comparison's operands in
    /// `calldata`.
    pub fn applies_to(&self, calldata: &[u8]) -> bool {
        let lhs = self.lhs.to_be_bytes::<32>();
        let rhs = self.rhs.to_be_bytes::<32>();
        CMP_WIDTHS.iter().any(|&width| {
            let lhs = &lhs[32 - width..];
            let rhs = &rhs[32 - width..];
            lhs != rhs && (contains_operand(calldata, lhs) || contains_operand(calldata, rhs))
        })
    }
}

/// An argument word that flips an observed comparison, measured by running the call again with
/// that word shifted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WordPatch {
    /// Byte offset of the word in the calldata, counting the selector.
    pub offset: usize,
    /// The word to write.
    pub word: U256,
}

impl WordPatch {
    /// Returns `calldata` with the word written, or `None` if the word is out of range or
    /// already there.
    fn apply(self, calldata: &[u8]) -> Option<Vec<u8>> {
        let word = self.word.to_be_bytes::<32>();
        let current = calldata.get(self.offset..self.offset.checked_add(32)?)?;
        if self.offset < SELECTOR_LEN || current == word {
            return None;
        }
        let mut mutated = calldata.to_vec();
        mutated[self.offset..self.offset + 32].copy_from_slice(&word);
        Some(mutated)
    }
}

/// Cmp mutation inputs recorded for one transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CmpHints {
    /// Observed comparisons whose operands occur in the calldata.
    pub operands: Vec<ComparisonHint>,
    /// Argument words measured to flip a comparison.
    pub patches: Vec<WordPatch>,
}

impl CmpHints {
    /// Returns whether there is nothing for a cmp mutation to apply.
    pub const fn is_empty(&self) -> bool {
        self.operands.is_empty() && self.patches.is_empty()
    }
}

/// Pure mutations shared by stateless and invariant sequence producers.
struct SequenceMutator;

impl SequenceMutator {
    fn splice(
        first: &[BasicTxDetails],
        second: &[BasicTxDetails],
        runner: &mut TestRunner,
    ) -> Vec<BasicTxDetails> {
        let rng = runner.rng();
        let start1 = rng.random_range(0..first.len());
        let end1 = rng.random_range(start1..first.len());
        let start2 = rng.random_range(0..second.len());
        let end2 = rng.random_range(start2..second.len());
        first[start1..=end1].iter().chain(&second[start2..=end2]).cloned().collect()
    }

    fn repeat(sequence: &[BasicTxDetails], runner: &mut TestRunner) -> Vec<BasicTxDetails> {
        let rng = runner.rng();
        let start = rng.random_range(0..sequence.len());
        let end = rng.random_range(start..=sequence.len());
        let repeated = sequence[rng.random_range(0..sequence.len())].clone();
        let mut result = Vec::with_capacity(sequence.len());
        result.extend_from_slice(&sequence[..start]);
        result.extend((start..end).map(|_| repeated.clone()));
        result.extend_from_slice(&sequence[end..]);
        result
    }

    fn interleave(
        first: &[BasicTxDetails],
        second: &[BasicTxDetails],
        runner: &mut TestRunner,
    ) -> Vec<BasicTxDetails> {
        first
            .iter()
            .zip(second)
            .map(
                |(first, second)| {
                    if runner.rng().random() { first.clone() } else { second.clone() }
                },
            )
            .collect()
    }

    fn prefix(
        sequence: &[BasicTxDetails],
        mut replacements: Vec<BasicTxDetails>,
    ) -> Vec<BasicTxDetails> {
        replacements.truncate(sequence.len());
        let mut result = sequence.to_vec();
        result[..replacements.len()].clone_from_slice(&replacements);
        result
    }

    fn suffix(
        sequence: &[BasicTxDetails],
        mut replacements: Vec<BasicTxDetails>,
    ) -> Vec<BasicTxDetails> {
        replacements.truncate(sequence.len());
        let mut result = sequence.to_vec();
        let retained = result.len() - replacements.len();
        result[retained..].clone_from_slice(&replacements);
        result
    }

    /// Mutates ABI arguments while retaining transaction metadata and optionally changing value.
    fn abi_mutate(
        tx: &mut BasicTxDetails,
        function: &Function,
        runner: &mut TestRunner,
        state: &FuzzState,
        fixtures: &FuzzFixtures,
        payable_value_weight: u32,
    ) -> Result<()> {
        if function.inputs.is_empty() || tx.call_details.calldata.len() < 4 {
            return Ok(());
        }
        if function.state_mutability == alloy_json_abi::StateMutability::Payable
            && runner.rng().random_ratio(payable_value_weight.min(100), 100)
        {
            tx.call_details.value = Some(generate_msg_value(runner));
        }
        let mut rounds = runner.rng().random_range(0..=function.inputs.len()).max(1);
        let indices = if function.inputs.len() <= 1 {
            vec![0]
        } else {
            (0..rounds).map(|_| runner.rng().random_range(0..function.inputs.len())).collect()
        };
        // Observed sub-calls and older corpus entries can match a selector without decoding, so
        // keep their calldata instead of aborting the campaign.
        let Ok(mut inputs) = function.abi_decode_input(&tx.call_details.calldata[4..]) else {
            return Ok(());
        };
        while rounds > 0 {
            let index = indices[rounds - 1];
            let param = function.inputs[index].selector_type().parse()?;
            let value = replace(&mut inputs[index], DynSolValue::Bool(false));
            inputs[index] = mutate_param_value(&param, value, runner, state);
            rounds -= 1;
        }
        let inputs = inputs
            .into_iter()
            .zip(&function.inputs)
            .map(|(value, input)| constrain_enum_value(value, input, fixtures))
            .collect::<Vec<_>>();
        tx.call_details.calldata =
            function.abi_encode_input(&inputs).map_err(|err| eyre!(err.to_string()))?.into();
        Ok(())
    }

    /// Applies one patch or operand replacement from `hints` and keeps the first whose calldata
    /// decodes.
    ///
    /// Patches are measured solutions, so they are tried before the operands half of the time.
    fn cmp_mutate(
        tx: &mut BasicTxDetails,
        function: &Function,
        hints: &CmpHints,
        runner: &mut TestRunner,
        fixtures: &FuzzFixtures,
    ) -> Result<bool> {
        if hints.is_empty() || tx.call_details.calldata.len() <= 4 {
            return Ok(false);
        }
        let config = AbiDecoderConfig::new().validate_words(true);
        let patches_first =
            hints.operands.is_empty() || (!hints.patches.is_empty() && runner.rng().random());
        let patch_order = rotated_indices(hints.patches.len(), runner);
        let operand_order = rotated_indices(hints.operands.len(), runner);

        let original = tx.call_details.calldata.clone();
        let from_patches = patch_order.map(|index| hints.patches[index].apply(&original));
        let from_operands = operand_order
            .map(|index| cmp_mutated_calldata(&original, hints.operands[index], runner));
        let candidates = if patches_first {
            Either::Left(from_patches.chain(from_operands))
        } else {
            Either::Right(from_operands.chain(from_patches))
        };

        for calldata in candidates.flatten() {
            if let Ok(inputs) = function.abi_decode_input_with_config(&calldata[4..], config)
                && inputs.iter().zip(&function.inputs).all(|(value, input)| {
                    constrain_enum_value(value.clone(), input, fixtures) == *value
                })
            {
                trace!(target: "corpus", "applied cmp mutation");
                tx.call_details.calldata = calldata.into();
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Returns the indices `0..len` starting at a random one and wrapping around.
fn rotated_indices(len: usize, runner: &mut TestRunner) -> impl Iterator<Item = usize> + use<> {
    let start = if len == 0 { 0 } else { runner.rng().random_range(0..len) };
    (0..len).map(move |offset| (start + offset) % len)
}

/// Operand widths, in bytes, that cmp mutations try to replace.
const CMP_WIDTHS: [usize; 6] = [32, 16, 8, 4, 2, 1];

fn cmp_mutated_calldata(
    calldata: &[u8],
    hint: ComparisonHint,
    runner: &mut TestRunner,
) -> Option<Vec<u8>> {
    let lhs = hint.lhs.to_be_bytes::<32>();
    let rhs = hint.rhs.to_be_bytes::<32>();
    let start = runner.rng().random_range(0..CMP_WIDTHS.len());
    for offset in 0..CMP_WIDTHS.len() {
        let width = CMP_WIDTHS[(start + offset) % CMP_WIDTHS.len()];
        let lhs = &lhs[32 - width..];
        let rhs = &rhs[32 - width..];
        if lhs == rhs {
            continue;
        }
        let pairs =
            if runner.rng().random() { [(lhs, rhs), (rhs, lhs)] } else { [(rhs, lhs), (lhs, rhs)] };
        for (pattern, replacement) in pairs {
            if let Some(mutated) = replace_operand(calldata, pattern, replacement, runner) {
                return Some(mutated);
            }
        }
    }
    None
}

/// Length of the function selector that cmp mutations never rewrite.
pub const SELECTOR_LEN: usize = 4;

/// Returns whether `pattern` can be searched for in `calldata` arguments.
fn is_replaceable_operand(calldata: &[u8], pattern: &[u8]) -> bool {
    !pattern.is_empty()
        && calldata.len() >= SELECTOR_LEN + pattern.len()
        && (pattern.len() == 32 || pattern.iter().any(|byte| *byte != 0))
}

/// Returns whether `pattern` occurs in `calldata` arguments.
fn contains_operand(calldata: &[u8], pattern: &[u8]) -> bool {
    is_replaceable_operand(calldata, pattern)
        && calldata[SELECTOR_LEN..].windows(pattern.len()).any(|window| window == pattern)
}

/// Returns the `patterns` that [`contains_operand`] finds in `calldata`.
///
/// All `patterns` must have the same width. The calldata is scanned once for all of them.
fn find_operands<'a>(
    calldata: &[u8],
    patterns: impl IntoIterator<Item = &'a [u8]>,
) -> HashSet<&'a [u8]> {
    let mut missing = patterns
        .into_iter()
        .filter(|pattern| is_replaceable_operand(calldata, pattern))
        .collect::<HashSet<_>>();
    let mut found = HashSet::default();
    let Some(width) = missing.iter().next().map(|pattern| pattern.len()) else { return found };
    for window in calldata[SELECTOR_LEN..].windows(width) {
        if let Some(pattern) = missing.take(window) {
            found.insert(pattern);
            if missing.is_empty() {
                break;
            }
        }
    }
    found
}

fn replace_operand(
    calldata: &[u8],
    pattern: &[u8],
    replacement: &[u8],
    runner: &mut TestRunner,
) -> Option<Vec<u8>> {
    if pattern.len() != replacement.len() || !is_replaceable_operand(calldata, pattern) {
        return None;
    }
    let search_len = calldata.len() - SELECTOR_LEN - pattern.len() + 1;
    let start = runner.rng().random_range(0..search_len);
    for offset in 0..search_len {
        let index = SELECTOR_LEN + ((start + offset) % search_len);
        if &calldata[index..index + pattern.len()] == pattern {
            let mut mutated = calldata.to_vec();
            mutated[index..index + replacement.len()].copy_from_slice(replacement);
            return Some(mutated);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CallDetails,
        invariant::{TargetedContract, TargetedContracts},
        strategies::EvmFuzzState,
    };
    use alloy_json_abi::JsonAbi;
    use alloy_primitives::{Address, Bytes, I256};
    use evm2::evm::InMemoryDB;
    use foundry_config::FuzzDictionaryConfig;
    use proptest::{prelude::Just, strategy::Strategy};
    use std::path::PathBuf;

    fn sentinel(runner: &mut TestRunner) -> u64 {
        runner.rng().random()
    }

    fn forced_weights(kind: usize) -> FuzzCorpusMutationWeights {
        let mut weights = FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 0,
            mutation_weight_cmp: 0,
        };
        match kind {
            0 => weights.mutation_weight_splice = 1,
            1 => weights.mutation_weight_repeat = 1,
            2 => weights.mutation_weight_interleave = 1,
            3 => weights.mutation_weight_prefix = 1,
            4 => weights.mutation_weight_suffix = 1,
            5 => weights.mutation_weight_abi = 1,
            _ => weights.mutation_weight_cmp = 1,
        }
        weights
    }

    fn tx(sender: u8) -> BasicTxDetails {
        BasicTxDetails {
            warp: Some(U256::from(sender)),
            roll: Some(U256::from(sender + 1)),
            sender: Address::with_last_byte(sender),
            call_details: CallDetails {
                target: Address::with_last_byte(10),
                calldata: Bytes::from(vec![sender]),
                value: Some(U256::from(sender)),
                gas_price: None,
                gas_starvation: None,
            },
        }
    }

    fn state() -> FuzzState {
        EvmFuzzState::new(&[], &InMemoryDB::default(), FuzzDictionaryConfig::default(), None)
            .stateless_worker()
    }

    fn generator_tx(sender: u8) -> TxGenerator {
        TxGenerator::from_strategy(Just(tx(sender)).boxed())
    }

    fn config() -> FuzzCorpusConfig {
        FuzzCorpusConfig { corpus_dir: Some(PathBuf::from("corpus")), ..Default::default() }
    }

    fn operand_hints(operands: impl IntoIterator<Item = ComparisonHint>) -> CmpHints {
        CmpHints { operands: operands.into_iter().collect(), patches: Vec::new() }
    }

    #[test]
    fn prefix_and_suffix_handle_sequence_edges() {
        let sequence = vec![tx(1), tx(2), tx(3)];
        assert_eq!(SequenceMutator::prefix(&sequence, Vec::new())[0].sender, sequence[0].sender);
        assert_eq!(SequenceMutator::suffix(&sequence, Vec::new())[2].sender, sequence[2].sender);
        assert_eq!(
            SequenceMutator::prefix(&sequence, vec![tx(9), tx(8), tx(7)])[2].sender,
            tx(7).sender
        );
        assert_eq!(SequenceMutator::suffix(&sequence, vec![tx(9)])[0].warp, sequence[0].warp);
    }

    #[test]
    fn splice_retains_singleton_entries() {
        let mut runner = TestRunner::deterministic();
        let result = SequenceMutator::splice(&[tx(1)], &[tx(2)], &mut runner);

        assert_eq!(
            result.iter().map(|tx| tx.sender).collect::<Vec<_>>(),
            [tx(1).sender, tx(2).sender]
        );
    }

    #[test]
    fn splice_can_select_final_transactions() {
        let first = [tx(1), tx(2)];
        let second = [tx(3), tx(4)];
        let mut runner = TestRunner::deterministic();
        let mut selected_first_final = false;
        let mut selected_second_final = false;

        for _ in 0..1000 {
            let result = SequenceMutator::splice(&first, &second, &mut runner);
            selected_first_final |= result.iter().any(|tx| tx.sender == first[1].sender);
            selected_second_final |= result.iter().any(|tx| tx.sender == second[1].sender);
        }

        assert!(selected_first_final, "splice never selected the first entry's final transaction");
        assert!(
            selected_second_final,
            "splice never selected the second entry's final transaction"
        );
    }

    #[test]
    fn repeat_can_replace_final_transaction() {
        let sequence = [tx(1), tx(2)];
        let mut runner = TestRunner::deterministic();
        let mut replaced_final = false;

        for _ in 0..1000 {
            let result = SequenceMutator::repeat(&sequence, &mut runner);
            replaced_final |= result[1].sender != sequence[1].sender;
        }

        assert!(replaced_final, "repeat never replaced the final transaction");
    }

    #[test]
    fn cmp_mutation_replaces_operand_and_retains_metadata() {
        let function = Function::parse("testCmp(uint256)").unwrap();
        let mut input = tx(7);
        input.call_details.calldata =
            function.abi_encode_input(&[DynSolValue::Uint(U256::from(7), 256)]).unwrap().into();
        let metadata = (input.warp, input.roll, input.sender, input.call_details.value);
        let mut runner = TestRunner::default();

        assert!(
            SequenceMutator::cmp_mutate(
                &mut input,
                &function,
                &operand_hints([ComparisonHint { lhs: U256::from(7), rhs: U256::from(42) }]),
                &mut runner,
                &FuzzFixtures::default(),
            )
            .unwrap()
        );
        let decoded = function.abi_decode_input(&input.call_details.calldata[4..]).unwrap();
        assert_eq!(decoded[0].as_uint().unwrap().0, U256::from(42));
        assert_eq!((input.warp, input.roll, input.sender, input.call_details.value), metadata);
    }

    #[test]
    fn cmp_mutation_writes_word_patch() {
        let function = Function::parse("testCmp(uint256,uint256)").unwrap();
        let mut input = tx(7);
        input.call_details.calldata = function
            .abi_encode_input(&[
                DynSolValue::Uint(U256::from(1), 256),
                DynSolValue::Uint(U256::from(5), 256),
            ])
            .unwrap()
            .into();
        let word = U256::MAX - U256::from(1_000_000u64);
        let hints =
            CmpHints { operands: Vec::new(), patches: vec![WordPatch { offset: 36, word }] };

        assert!(
            SequenceMutator::cmp_mutate(
                &mut input,
                &function,
                &hints,
                &mut TestRunner::default(),
                &FuzzFixtures::default(),
            )
            .unwrap()
        );
        let decoded = function.abi_decode_input(&input.call_details.calldata[4..]).unwrap();
        assert_eq!(decoded[0].as_uint().unwrap().0, U256::from(1));
        assert_eq!(decoded[1].as_uint().unwrap().0, word);
    }

    #[test]
    fn cmp_mutation_skips_word_patch_that_changes_nothing_or_does_not_decode() {
        let function = Function::parse("testCmp(uint8)").unwrap();
        let original = function.abi_encode_input(&[DynSolValue::Uint(U256::from(7), 8)]).unwrap();
        for word in [U256::from(7), U256::from(0x100)] {
            let mut input = tx(7);
            input.call_details.calldata = original.clone().into();
            let hints =
                CmpHints { operands: Vec::new(), patches: vec![WordPatch { offset: 4, word }] };
            assert!(
                !SequenceMutator::cmp_mutate(
                    &mut input,
                    &function,
                    &hints,
                    &mut TestRunner::default(),
                    &FuzzFixtures::default(),
                )
                .unwrap()
            );
            assert_eq!(input.call_details.calldata.as_ref(), original);
        }
    }

    #[test]
    fn abi_mutation_keeps_undecodable_calldata() {
        let function = Function::parse("test(uint256)").unwrap();
        let mut input = tx(1);
        input.call_details.calldata = function.selector().to_vec().into();
        let calldata = input.call_details.calldata.clone();

        SequenceMutator::abi_mutate(
            &mut input,
            &function,
            &mut TestRunner::deterministic(),
            &state(),
            &FuzzFixtures::default(),
            0,
        )
        .unwrap();
        assert_eq!(input.call_details.calldata, calldata);
    }

    #[test]
    fn cmp_mutation_rejects_dirty_value_words() {
        let mut runner = TestRunner::deterministic();
        for (signature, value, lhs, rhs) in [
            ("test(bool)", DynSolValue::Bool(true), U256::from(1), U256::from(4)),
            ("test(bool)", DynSolValue::Bool(false), U256::ZERO, U256::from(4)),
            (
                "test(bool[2])",
                DynSolValue::FixedArray(vec![DynSolValue::Bool(false); 2]),
                U256::ZERO,
                U256::from(4),
            ),
            ("test(uint8)", DynSolValue::Uint(U256::from(7), 8), U256::from(7), U256::from(0x107)),
            (
                "test(address)",
                DynSolValue::Address(Address::with_last_byte(1)),
                U256::from(1),
                (U256::from(1) << 160) | U256::from(1),
            ),
        ] {
            let function = Function::parse(signature).unwrap();
            let original = function.abi_encode_input(&[value]).unwrap();
            let mut input = tx(7);
            input.call_details.calldata = original.clone().into();
            for _ in 0..100 {
                assert!(
                    !SequenceMutator::cmp_mutate(
                        &mut input,
                        &function,
                        &operand_hints([ComparisonHint { lhs, rhs }]),
                        &mut runner,
                        &FuzzFixtures::default(),
                    )
                    .unwrap(),
                    "{signature}"
                );
                assert_eq!(input.call_details.calldata.as_ref(), original);
            }
        }
    }

    #[test]
    fn cmp_mutation_accepts_values_solidity_accepts() {
        let mut runner = TestRunner::deterministic();
        let encode = |signature, value| {
            Function::parse(signature).unwrap().abi_encode_input(&[value]).unwrap()
        };
        let replace_byte = |mut calldata: Vec<u8>, index: usize, byte| {
            calldata[index] = byte;
            calldata
        };
        let bytes = encode("test(bytes)", DynSolValue::Bytes(vec![0xaa; 40]));
        let string = encode("test(string)", DynSolValue::String("abcd".into()));
        for (signature, original, lhs, rhs, expected) in [
            (
                "test(bool)",
                encode("test(bool)", DynSolValue::Bool(false)),
                U256::ZERO,
                U256::from(1),
                encode("test(bool)", DynSolValue::Bool(true)),
            ),
            (
                "test(int8)",
                encode("test(int8)", DynSolValue::Int(I256::ZERO, 8)),
                U256::ZERO,
                U256::MAX,
                encode("test(int8)", DynSolValue::Int(I256::MINUS_ONE, 8)),
            ),
            // Shortened `bytes` length; the stale payload stays in the padding.
            (
                "test(bytes)",
                bytes.clone(),
                U256::from(40),
                U256::from(5),
                replace_byte(bytes, 67, 5),
            ),
            // Non-UTF-8 `string` payload.
            (
                "test(string)",
                string.clone(),
                U256::from(0x61),
                U256::from(0xff),
                replace_byte(string, 68, 0xff),
            ),
        ] {
            let function = Function::parse(signature).unwrap();
            let mut input = tx(7);
            input.call_details.calldata = original.into();
            assert!(
                SequenceMutator::cmp_mutate(
                    &mut input,
                    &function,
                    &operand_hints([ComparisonHint { lhs, rhs }]),
                    &mut runner,
                    &FuzzFixtures::default(),
                )
                .unwrap(),
                "{signature}"
            );
            assert_eq!(input.call_details.calldata.as_ref(), expected, "{signature}");
        }
    }

    #[test]
    fn stateless_fresh_and_disabled_mutators_generate_one_transaction() {
        let function = Function::parse("test(uint256)").unwrap();
        let corpus_tx = tx(1);
        let corpus = [CorpusEntryView::new(std::slice::from_ref(&corpus_tx), &[]).unwrap()];
        for disable_mutators in [false, true] {
            let mut config = config();
            config.corpus_random_sequence_weight = if disable_mutators { 0 } else { 100 };
            if disable_mutators {
                config.mutation_weights.mutation_weight_abi = 0;
                config.mutation_weights.mutation_weight_cmp = 0;
            }
            let generator =
                SequenceGenerator::stateless(generator_tx(9), state(), function.clone(), &config)
                    .unwrap();
            let plan = generator
                .start(&mut TestRunner::default(), corpus.len(), |i| Ok(corpus[i]), true)
                .unwrap();
            assert_eq!(plan.initial().len(), 1);
            assert_eq!(plan.initial()[0].sender, tx(9).sender);
            assert_eq!(plan.initial()[0].call_details.value, tx(9).call_details.value);
            assert_eq!(plan.source(), None);
        }
    }

    #[test]
    fn sequence_plan_continues_corpus_or_generates_when_unavailable() {
        let mut config = config();
        config.corpus_random_sequence_weight = 0;
        config.mutation_weights.mutation_weight_splice = 1;
        config.mutation_weights.mutation_weight_repeat = 0;
        config.mutation_weights.mutation_weight_interleave = 0;
        config.mutation_weights.mutation_weight_prefix = 0;
        config.mutation_weights.mutation_weight_suffix = 0;
        config.mutation_weights.mutation_weight_abi = 0;
        config.mutation_weights.mutation_weight_cmp = 0;
        let targets = FuzzRunIdentifiedContracts::new(TargetedContracts::new(), false);
        let generator =
            SequenceGenerator::invariant(generator_tx(9), state(), targets, &config).unwrap();
        let mut runner = TestRunner::default();
        let plan = SequencePlan {
            initial: InitialSequence::Multiple(vec![tx(1), tx(2)]),
            continuation: generator.continuation(),
            tx: generator.tx,
            source: Some(0),
        };

        assert_eq!(plan.next(&mut runner, false, 1).unwrap().sender, tx(2).sender);
        assert_eq!(plan.next(&mut runner, true, 1).unwrap().sender, tx(9).sender);
        assert_eq!(plan.next(&mut runner, false, 2).unwrap().sender, tx(9).sender);
    }

    #[test]
    fn continuation_preserves_gate_draw_order() {
        for (fresh_weight, discarded, depth, expected_sender, draws_gate) in [
            (0, false, 1, 2, false),
            (100, false, 1, 9, true),
            (50, false, 2, 9, true),
            (50, true, 1, 9, false),
        ] {
            let plan = SequencePlan {
                initial: InitialSequence::Multiple(vec![tx(1), tx(2)]),
                tx: generator_tx(9),
                continuation: Continuation::Initial { fresh_weight },
                source: Some(0),
            };
            let mut actual = TestRunner::deterministic();
            let mut reference = TestRunner::deterministic();
            if draws_gate {
                let _ = reference.rng().random_ratio(fresh_weight, 100);
            }
            assert_eq!(
                plan.next(&mut actual, discarded, depth).unwrap().sender,
                tx(expected_sender).sender
            );
            assert_eq!(sentinel(&mut actual), sentinel(&mut reference));
        }
    }

    #[test]
    fn forced_invariant_mutations_preserve_old_selection_draws() {
        let sequences = [vec![tx(1), tx(2), tx(3)], vec![tx(4), tx(5), tx(6)]];
        let entries = sequences
            .iter()
            .map(|sequence| CorpusEntryView::new(sequence, &[]).unwrap())
            .collect::<Vec<_>>();
        for kind in 0..7 {
            let mut config = config();
            config.mutation_weights = forced_weights(kind);
            let generator = SequenceGenerator::invariant(
                generator_tx(9),
                state(),
                FuzzRunIdentifiedContracts::new(TargetedContracts::new(), false),
                &config,
            )
            .unwrap();
            let mut actual = TestRunner::deterministic();
            let mut reference = TestRunner::deterministic();

            // The legacy producer selected the mutation, both corpus entries, and then the source
            // before making operation-specific draws. Keep these draws explicit: this test is
            // intended to catch seemingly harmless reordering during further extraction work.
            let distribution = WeightedIndex::new(
                [kind == 0, kind == 1, kind == 2, kind == 3, kind == 4, kind == 5, kind == 6]
                    .map(u32::from),
            )
            .unwrap();
            assert_eq!(distribution.sample(reference.rng()), kind);
            let a = reference.rng().random_range(0..entries.len());
            let b = reference.rng().random_range(0..entries.len());
            let source = match kind {
                0 | 2 => a,
                _ => {
                    if reference.rng().random() {
                        a
                    } else {
                        b
                    }
                }
            };
            // ABI/CMP always selected a fallback transaction after choosing the source.
            if kind >= 5 {
                let _ = reference.rng().random_range(0..entries[source].transactions.len());
            }

            let plan =
                generator.start(&mut actual, entries.len(), |i| Ok(entries[i]), true).unwrap();
            assert_eq!(plan.source(), Some(source), "mutation family {kind}");
            // For argument mutation there are no matching artifacts, so the fallback index is the
            // final draw. Structural mutations make additional operation-specific draws and are
            // covered independently by the mutator unit tests.
            if kind >= 5 {
                assert_eq!(
                    sentinel(&mut actual),
                    sentinel(&mut reference),
                    "mutation family {kind}"
                );
            }
        }
    }

    #[test]
    fn stateless_plan_never_exposes_continuation() {
        let generator = SequenceGenerator::stateless(
            generator_tx(9),
            state(),
            Function::parse("test()").unwrap(),
            &config(),
        )
        .unwrap();
        let plan = generator
            .start(&mut TestRunner::deterministic(), 0, |_| unreachable!(), false)
            .unwrap();
        assert!(plan.next(&mut TestRunner::deterministic(), false, 0).is_err());
    }

    #[test]
    fn overflowing_effective_mutation_weight_is_rejected() {
        let mut config = config();
        config.mutation_weights.mutation_weight_splice = u32::MAX;
        config.mutation_weights.mutation_weight_repeat = 1;
        assert!(
            SequenceGenerator::stateless(
                generator_tx(1),
                state(),
                Function::parse("test()").unwrap(),
                &config,
            )
            .is_err()
        );
    }

    #[test]
    fn invariant_cmp_only_does_not_fallback_to_abi() {
        let target = Address::with_last_byte(42);
        let function = Function::parse("test(uint256)").unwrap();
        let mut abi = JsonAbi::new();
        abi.functions.entry(function.name.clone()).or_default().push(function.clone());
        let mut contracts = TargetedContracts::new();
        contracts.insert(target, TargetedContract::new("Target".into(), abi));
        let mut original = tx(1);
        original.call_details.target = target;
        original.call_details.calldata =
            function.abi_encode_input(&[DynSolValue::Uint(U256::from(7), 256)]).unwrap().into();
        let sequence = [original.clone()];
        let corpus = [CorpusEntryView::new(&sequence, &[]).unwrap()];
        let mut config = config();
        config.mutation_weights = FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 0,
            mutation_weight_cmp: 1,
        };
        let generator = SequenceGenerator::invariant(
            generator_tx(9),
            state(),
            FuzzRunIdentifiedContracts::new(contracts, false),
            &config,
        )
        .unwrap();
        let plan = generator
            .start(&mut TestRunner::default(), corpus.len(), |i| Ok(corpus[i]), true)
            .unwrap();
        assert_eq!(plan.initial()[0].call_details.calldata, original.call_details.calldata);
    }

    #[test]
    fn malformed_corpus_views_are_rejected_without_panicking() {
        assert!(CorpusEntryView::new(&[], &[]).is_err());
        let sequence = [tx(1)];
        let comparisons = [CmpHints::default(), CmpHints::default()];
        assert!(CorpusEntryView::new(&sequence, &comparisons).is_err());

        let generator = SequenceGenerator::stateless(
            generator_tx(9),
            state(),
            Function::parse("test(uint256)").unwrap(),
            &config(),
        )
        .unwrap();
        let result = generator.start(
            &mut TestRunner::deterministic(),
            1,
            |_| CorpusEntryView::new(&[], &[]),
            true,
        );
        assert!(result.is_err());
    }

    #[test]
    fn start_accesses_at_most_two_corpus_entries() {
        let mut config = config();
        config.mutation_weights.mutation_weight_splice = 1;
        config.mutation_weights.mutation_weight_repeat = 0;
        config.mutation_weights.mutation_weight_interleave = 0;
        config.mutation_weights.mutation_weight_prefix = 0;
        config.mutation_weights.mutation_weight_suffix = 0;
        config.mutation_weights.mutation_weight_abi = 0;
        config.mutation_weights.mutation_weight_cmp = 0;
        let generator = SequenceGenerator::invariant(
            generator_tx(9),
            state(),
            FuzzRunIdentifiedContracts::new(TargetedContracts::new(), false),
            &config,
        )
        .unwrap();
        let sequence = [tx(1)];
        let mut accesses = 0;
        generator
            .start(
                &mut TestRunner::deterministic(),
                10_000,
                |_| {
                    accesses += 1;
                    CorpusEntryView::new(&sequence, &[])
                },
                true,
            )
            .unwrap();
        assert_eq!(accesses, 2);
    }

    #[test]
    fn applicable_hints_dedup_and_drop_operands_missing_from_calldata() {
        let function = Function::parse("testCmp(uint256)").unwrap();
        let calldata = function.abi_encode_input(&[DynSolValue::Uint(U256::from(7), 256)]).unwrap();
        let hint =
            |lhs: u64, rhs: u64| ComparisonHint { lhs: U256::from(lhs), rhs: U256::from(rhs) };

        let hints = [hint(7, 42), hint(1000, 2000), hint(7, 42), hint(5, 5), hint(42, 7)];
        let applicable = ComparisonHint::applicable(&calldata, hints);
        assert_eq!(applicable, [hint(7, 42), hint(42, 7)]);
        for hint in hints {
            let mut input = tx(7);
            input.call_details.calldata = calldata.clone().into();
            let mutated = SequenceMutator::cmp_mutate(
                &mut input,
                &function,
                &operand_hints([hint]),
                &mut TestRunner::default(),
                &FuzzFixtures::default(),
            )
            .unwrap();
            assert_eq!(mutated, applicable.contains(&hint));
        }
    }

    #[test]
    fn applicable_hints_match_per_hint_filter() {
        fn word(rng: &mut impl Rng, bytes: &[u8]) -> U256 {
            let mut word = [0u8; 32];
            let start = 32 - rng.random_range(0..=bytes.len().min(32));
            word[start..].copy_from_slice(&bytes[..32 - start]);
            U256::from_be_bytes(word)
        }

        let mut runner = TestRunner::deterministic();
        let rng = runner.rng();
        let (mut kept, mut dropped) = (0, 0);
        for _ in 0..1000 {
            // A small byte alphabet makes partial and repeated operand matches common.
            let len = rng.random_range(0..100);
            let calldata = (0..len).map(|_| rng.random_range(0..3u8)).collect::<Vec<_>>();
            let hints = (0..rng.random_range(0..16))
                .map(|_| {
                    let random = (0..32).map(|_| rng.random_range(0..3u8)).collect::<Vec<_>>();
                    let start = rng.random_range(0..=calldata.len());
                    let lhs = word(rng, &random);
                    let rhs = word(rng, &calldata[start..]);
                    if rng.random() {
                        ComparisonHint { lhs, rhs }
                    } else {
                        ComparisonHint { lhs: rhs, rhs: lhs }
                    }
                })
                .collect::<Vec<_>>();
            let mut seen = HashSet::<ComparisonHint>::default();
            let expected = hints
                .iter()
                .copied()
                .filter(|hint| seen.insert(*hint) && hint.applies_to(&calldata))
                .collect::<Vec<_>>();
            kept += expected.len();
            dropped += seen.len() - expected.len();
            assert_eq!(ComparisonHint::applicable(&calldata, hints), expected);
        }
        assert!(kept > 1000 && dropped > 500, "kept {kept}, dropped {dropped}");
    }
}
