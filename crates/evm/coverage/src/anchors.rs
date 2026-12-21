use super::{
    CoverageItemKind, ExecutionAnchor, ExecutionAnchorKind, ItemAnchor, ItemAnchors, SourceLocation,
};
use crate::analysis::{
    BranchKind, EmptySpecialFunctionKind, IfArms, SourceAnalysis, TernaryArms, UniqueCallee,
};
use alloy_primitives::{
    U256,
    map::rustc_hash::{FxHashMap, FxHashSet},
};
use evm2::interpreter::op as opcode;
use eyre::ensure;
use foundry_compilers::artifacts::sourcemap::{Jump, SourceElement, SourceMap};
use foundry_evm_core::{bytecode::InstIter, ic::IcPcMap};
use std::{cell::OnceCell, ops::Range, sync::Arc};

impl ItemAnchor {
    fn from_instruction(
        instruction: Option<usize>,
        ic_pc_map: &IcPcMap,
        item_id: u32,
        loc: &SourceLocation,
    ) -> eyre::Result<Self> {
        let instruction = instruction.ok_or_else(|| {
            eyre::eyre!("Could not find anchor: No matching instruction in range {loc}")
        })?;
        Ok(Self {
            instruction: ic_pc_map.get(instruction as u32).ok_or_else(|| {
                eyre::eyre!("We found an anchor, but we can't translate it to a program counter")
            })?,
            item_id,
        })
    }

    fn from_branch(item_id: u32, next_pc: usize, immediate: &[u8]) -> eyre::Result<(Self, Self)> {
        let pc_jump = jump_destination(immediate)?;
        Ok((
            Self { item_id, instruction: (next_pc + 1).try_into()? },
            Self { item_id, instruction: pc_jump },
        ))
    }
}

/// An anchor with the conditional jump whose taken edge it counts and the jumps that enter the
/// fallthrough from elsewhere, as in [`ItemAnchors::jumps`] and [`ItemAnchors::entries`].
type EdgeAnchor = (ItemAnchor, Option<u32>, Vec<(u32, bool)>);

/// Decodes a push immediate as a program counter.
fn jump_destination(immediate: &[u8]) -> eyre::Result<u32> {
    // We do not support program counters bigger than u32.
    ensure!(immediate.len() <= 4, "jump destination overflow");
    let mut pc_bytes = [0u8; 4];
    pc_bytes[4 - immediate.len()..].copy_from_slice(immediate);
    Ok(u32::from_be_bytes(pc_bytes))
}

/// Attempts to find anchors for the given items using the given source map and bytecode.
pub fn find_anchors(
    bytecode: &[u8],
    source_map: &SourceMap,
    ic_pc_map: &IcPcMap,
    analysis: &SourceAnalysis,
    function_selectors: &[([u8; 4], Arc<str>)],
) -> ItemAnchors {
    let mut anchors = ItemAnchors::default();
    let index = AnchorIndex::new(bytecode, source_map, ic_pc_map);
    // Whether the external function with the selector can run the function that holds `loc`.
    let selector_reaches = |selector: [u8; 4], loc: &SourceLocation| {
        function_selectors
            .iter()
            .any(|(known, name)| *known == selector && analysis.function_reaches(name, loc))
    };
    let span_reaches = |source: usize, bytes: &Range<u32>, loc: &SourceLocation| {
        analysis.span_reaches(source, bytes, loc)
    };
    let reach = Reach { selector: &selector_reaches, span: &span_reaches };
    // Path 0 is the fallthrough and path 1 the jump target, unless `swapped`. The jump target
    // counts the jump's executions minus its fallthrough's.
    let select_branch = |(fallthrough, taken): (ItemAnchor, ItemAnchor), path_id, swapped| {
        let jump = Some(fallthrough.instruction - 1);
        match (path_id, swapped) {
            (0, false) | (1, true) => (fallthrough, None, Vec::new()),
            (1, false) | (0, true) => (taken, jump, Vec::new()),
            _ => panic!("too many path IDs for branch"),
        }
    };
    let mut seen_sources = FxHashSet::default();
    source_map
        .iter()
        .filter_map(|element| element.index())
        .filter(|&source| seen_sources.insert(source))
        .flat_map(|source| analysis.items_for_source_enumerated(source))
        .filter_map(|(item_id, item)| {
            if analysis.empty_special_function_kind(item_id).is_some() {
                return None;
            }
            let anchor_loc = item.anchor_loc.as_ref().unwrap_or(&item.loc);
            let recover = || {
                let hints = analysis.anchor_hints(item_id)?;
                if let Some(guard) = &hints.revert_guard
                    && let Some((anchor, jump)) = index.revert_guard(item_id, guard)
                {
                    return Some((anchor, jump, vec![]));
                }
                hints
                    .alias_function
                    .as_ref()
                    .and_then(|function| {
                        index.alias_return(item_id, function).map(|anchor| (anchor, None, vec![]))
                    })
                    .or_else(|| {
                        hints.unique_callee.as_ref().and_then(|hint| {
                            index
                                .unique_callee_entry(item_id, hint)
                                .map(|anchor| (anchor, None, vec![]))
                        })
                    })
            };
            if let CoverageItemKind::Branch { branch_id, path_id, .. } = item.kind
                && let Some(BranchKind::If(arms)) =
                    analysis.branch_kind(item.loc.source_id as u32, branch_id)
            {
                let arm = if path_id == 0 { Some(&arms.then_arm) } else { arms.else_arm.as_ref() };
                // The first instruction of an arm with code anchors it. Without code, only the
                // jump's edge can count it, and when that is ambiguous the arm stays unanchored
                // instead of taking an instruction that runs with the jump, such as its target.
                if !arm.is_some_and(|arm| index.has_own_code(arm)) {
                    return index
                        .if_edge(item_id, path_id, &item.loc, arms, &|callee| {
                            analysis.callee_calls(callee)
                        })
                        .or_else(recover);
                }
            }
            match item.kind {
                CoverageItemKind::Branch { path_id: 1, is_first_opcode: true, .. }
                    if item.anchor_loc.is_some() =>
                {
                    index.simple(item_id, anchor_loc).map(|anchor| (anchor, None, vec![])).or_else(
                        |_| {
                            index
                                .branch(item_id, &item.loc, false, None)
                                .map(|anchors| select_branch(anchors, 1, false))
                        },
                    )
                }
                CoverageItemKind::Branch { branch_id, path_id, is_first_opcode: false } => {
                    let kind = analysis.branch_kind(item.loc.source_id as u32, branch_id);
                    let exact = matches!(kind, Some(BranchKind::Ternary(_)));
                    // A Yul `if` owns the jump outside its body, not those of nested branches.
                    let body = match kind {
                        Some(BranchKind::YulIf(body)) => Some(body),
                        _ => None,
                    };
                    index.branch(item_id, anchor_loc, exact, body).map(|anchors| {
                        let entries = if body.is_some() {
                            index.fallthrough_entries(&anchors).unwrap_or_default()
                        } else {
                            vec![]
                        };
                        // The failing side of a `require`, the false arm of a ternary and the body
                        // of a Yul `if` are path 0, wherever the compiler placed them.
                        let swapped = match kind {
                            Some(BranchKind::Require) => index.taken_fails(&anchors, anchor_loc),
                            Some(BranchKind::Ternary(arms)) => {
                                index.true_arm_falls_through(&anchors, arms)
                            }
                            Some(BranchKind::YulIf(body)) => index
                                .taken_starts_in(&anchors, body)
                                .unwrap_or_else(|| index.jump_is_body(&anchors, body)),
                            None | Some(BranchKind::If(_)) => false,
                        };
                        let (anchor, jump, _) = select_branch(anchors, path_id, swapped);
                        (anchor, jump, entries)
                    })
                }
                CoverageItemKind::Function { .. } => index
                    .function(item_id, anchor_loc, &reach)
                    .map(|(anchor, entries)| (anchor, None, entries)),
                _ => index
                    .simple_unshared(item_id, anchor_loc, &reach)
                    .map(|(anchor, entries)| (anchor, None, entries)),
            }
            .or_else(|error| recover().ok_or(error))
            .inspect_err(|err| warn!(%item, %err, "could not find anchor"))
            .ok()
        })
        .for_each(|(anchor, jump, entries)| {
            if let Some(jump) = jump {
                anchors.jumps.insert(anchors.anchors.len(), jump);
            }
            if !entries.is_empty() {
                anchors.entries.insert(anchors.anchors.len(), entries);
            }
            anchors.anchors.push(anchor);
        });
    anchors
}

/// Finds execution-based anchors for empty constructors, receive functions, and fallbacks in a
/// contract.
pub fn find_execution_anchors(
    source_id: u32,
    contract_name: &str,
    analysis: &SourceAnalysis,
) -> Vec<ExecutionAnchor> {
    analysis
        .empty_special_function_ids(source_id, contract_name)
        .filter_map(|item_id| {
            analysis.empty_special_function_kind(item_id).map(|kind| ExecutionAnchor {
                item_id,
                kind: match kind {
                    EmptySpecialFunctionKind::Constructor => ExecutionAnchorKind::Constructor,
                    EmptySpecialFunctionKind::Receive => ExecutionAnchorKind::Receive,
                    EmptySpecialFunctionKind::Fallback => ExecutionAnchorKind::Fallback,
                },
            })
        })
        .collect()
}

/// The most static jumps `AnchorIndex::trace` follows.
const MAX_TRACE_HOPS: usize = 8;

/// Source map and branch lookups precomputed once per bytecode.
struct AnchorIndex<'a> {
    bytecode: &'a [u8],
    source_map: &'a SourceMap,
    /// The program counter of every instruction, by instruction counter.
    pcs: Vec<u32>,
    ic_pc_map: &'a IcPcMap,
    /// `(source id, offset, instruction)`, sorted for source range lookups.
    entries: Vec<(i32, u32, usize)>,
    /// `(ic, next pc, push immediate)` for every push that feeds a `JUMPI`.
    branches: Vec<(usize, usize, &'a [u8])>,
    /// Straight-line instruction ranges ending in REVERT or INVALID, ordered by start.
    reverting_runs: Vec<Range<usize>>,
    /// `(JUMPDEST, start of its straight-line run)` for every `JUMPDEST` that the previous
    /// instruction falls through to, ordered. A run starts after a `JUMP`, `STOP`, `RETURN`,
    /// `REVERT`, `INVALID`, `SELFDESTRUCT`, or a `JUMPI` that can skip to something other than a
    /// failure stub or a block that jumps to one. A `JUMP` that no source element maps does not
    /// end a run.
    fallen_into: Vec<(usize, usize)>,
    /// `(target pc, push instruction)` for every push that feeds a `JUMP` or `JUMPI`, sorted.
    jumps: Vec<(u32, usize)>,
    /// `(target pc, push instruction)` for every push of a `JUMPDEST` address, sorted. Unlike
    /// `jumps`, this includes return addresses that code pushes before jumping to a helper.
    address_pushes: Vec<(u32, usize)>,
    /// Whether execution can fall through from the previous instruction into each instruction.
    falls_through: Vec<bool>,
    /// Which external functions run each block, computed when first needed.
    selector_reach: OnceCell<SelectorReach>,
}

/// The selectors of the external functions that can run each block, by static jumps.
struct SelectorReach {
    /// The block of every instruction, by instruction counter. A block starts at a `JUMPDEST`.
    block_of: Vec<usize>,
    /// The selectors that reach each block.
    selectors: Vec<Vec<[u8; 4]>>,
    /// The program counter of the `JUMPI` of each selector's dispatcher check, when the
    /// instruction after it is reached only by falling through, so that the taken executions are
    /// the jump's minus that instruction's.
    checks: FxHashMap<[u8; 4], u32>,
    /// The span of the largest source element of each source, which is its contract.
    contracts: FxHashMap<i32, (u32, u32)>,
}

/// Whether the function that holds a source range can run the function that holds a location.
type SpanReach<'a> = dyn Fn(usize, &Range<u32>, &SourceLocation) -> Option<bool> + 'a;

/// Which functions can run the function that holds some code.
struct Reach<'a> {
    /// Whether the external function with the selector can run the function that holds `loc`.
    selector: &'a dyn Fn([u8; 4], &SourceLocation) -> bool,
    /// Whether the function that holds the source range can run the function that holds `loc`, or
    /// `None` when no function holds the range.
    span: &'a SpanReach<'a>,
}

/// An anchor with the jumps whose taken executions do not count for it.
type Anchored = (ItemAnchor, Vec<(u32, bool)>);

impl<'a> AnchorIndex<'a> {
    fn new(bytecode: &'a [u8], source_map: &'a SourceMap, ic_pc_map: &'a IcPcMap) -> Self {
        let mut entries = source_map
            .iter()
            .enumerate()
            .map(|(instruction, element)| (element.index_i32(), element.offset(), instruction))
            .collect::<Vec<_>>();
        entries.sort_unstable();
        let mut pcs = Vec::new();
        let mut branches = Vec::new();
        let mut reverting_runs = Vec::new();
        let mut jumps = Vec::new();
        // `(value, push instruction, feeds a jump)` for every push of at most four bytes.
        let mut pushes = Vec::new();
        let mut falls_through = Vec::new();
        let mut opcodes = Vec::new();
        // `(pc, instruction)` of every `JUMPDEST`.
        let mut jumpdests = Vec::new();
        // Instructions that end a straight-line run, and `(JUMPI, static target pc)` pairs.
        let mut run_ends = Vec::new();
        let mut conditional_jumps = Vec::new();
        // `(run, static target pc)` of every run ending in a `JUMP`.
        let mut jump_runs = Vec::new();
        let mut run_start = 0;
        let mut prev = opcode::STOP;
        let mut prev_target = None;
        for (ic, (pc, inst)) in InstIter::new(bytecode).with_pc().enumerate() {
            opcodes.push(inst.opcode.get());
            falls_through.push(!matches!(
                prev,
                opcode::JUMP
                    | opcode::STOP
                    | opcode::RETURN
                    | opcode::REVERT
                    | opcode::INVALID
                    | opcode::SELFDESTRUCT
            ));
            pcs.push(pc as u32);
            match inst.opcode.get() {
                opcode::JUMPDEST => jumpdests.push((pc, ic)),
                opcode::JUMPI => conditional_jumps.push((ic, prev_target)),
                opcode::JUMP => {
                    jump_runs.push((run_start..ic + 1, prev_target));
                    // A compiler-generated helper, such as an ABI decoder, returns to the code
                    // that called it, so its `JUMP` does not end the caller's run.
                    if source_map.get(ic).is_none_or(|e| e.index().is_some()) {
                        run_ends.push(ic);
                    }
                }
                opcode::STOP
                | opcode::RETURN
                | opcode::REVERT
                | opcode::INVALID
                | opcode::SELFDESTRUCT => run_ends.push(ic),
                _ => {}
            }
            prev_target = (opcode::PUSH1..=opcode::PUSH4)
                .contains(&inst.opcode.get())
                .then(|| inst.immediate.iter().fold(0, |acc, &byte| acc << 8 | byte as usize));
            match inst.opcode.get() {
                opcode::REVERT | opcode::INVALID => {
                    reverting_runs.push(run_start..ic + 1);
                    run_start = ic + 1;
                }
                // A JUMPDEST begins a basic block, so a failure stub led by one is part of its run.
                // Adjacent JUMPDESTs share the run started by the first.
                opcode::JUMPDEST if prev != opcode::JUMPDEST => run_start = ic,
                opcode::JUMP
                | opcode::JUMPI
                | opcode::STOP
                | opcode::RETURN
                | opcode::SELFDESTRUCT => run_start = ic + 1,
                _ => {}
            }
            prev = inst.opcode.get();
            if (opcode::PUSH1..=opcode::PUSH32).contains(&inst.opcode.get()) {
                // Stop where the source map ends.
                if source_map.get(ic).is_none() {
                    break;
                }
                let next_pc = pc + inst.immediate.len() + 1;
                let jump = bytecode.get(next_pc).copied();
                if jump == Some(opcode::JUMPI) {
                    branches.push((ic, next_pc, inst.immediate));
                }
                if inst.immediate.len() <= 4 {
                    let target = inst.immediate.iter().fold(0, |acc, &byte| acc << 8 | byte as u32);
                    let feeds_jump = matches!(jump, Some(opcode::JUMP | opcode::JUMPI));
                    pushes.push((target, ic, feeds_jump));
                    if feeds_jump {
                        jumps.push((target, ic));
                    }
                }
            }
        }
        jumps.sort_unstable();
        let jumpdest_at = |pc: Option<usize>| {
            pc.and_then(|pc| jumpdests.binary_search_by_key(&pc, |&(pc, _)| pc).ok())
                .map(|i| jumpdests[i].1)
        };
        // A push of a `JUMPDEST` address is a jump or a return address when it feeds a jump, or
        // when the code after it reaches a `JUMP` or `JUMPI` before it halts, as a call does. Other
        // pushes are constants.
        let mut reaches_jump = vec![false; opcodes.len()];
        let mut next = false;
        for (ic, &op) in opcodes.iter().enumerate().rev() {
            next = match op {
                opcode::JUMP | opcode::JUMPI => true,
                opcode::STOP
                | opcode::RETURN
                | opcode::REVERT
                | opcode::INVALID
                | opcode::SELFDESTRUCT => false,
                _ => next,
            };
            reaches_jump[ic] = next;
        }
        let mut address_pushes = pushes
            .into_iter()
            .filter(|&(target, ic, feeds_jump)| {
                jumpdest_at(Some(target as usize)).is_some() && (feeds_jump || reaches_jump[ic])
            })
            .map(|(target, ic, _)| (target, ic))
            .collect::<Vec<_>>();
        address_pushes.sort_unstable();
        // A run that jumps to a failure stub, such as a panic helper call, is a failure stub too.
        let failing_jump_runs = jump_runs
            .into_iter()
            .filter(|&(_, target)| {
                jumpdest_at(target).is_some_and(|ic| in_reverting_run(&reverting_runs, ic))
            })
            .map(|(run, _)| run)
            .collect::<Vec<_>>();
        // A `JUMPI` ends a run unless it can only skip to a failure stub.
        run_ends.extend(conditional_jumps.into_iter().filter_map(|(ic, target)| {
            let fails = jumpdest_at(target).is_some_and(|ic| {
                in_reverting_run(&reverting_runs, ic) || in_reverting_run(&failing_jump_runs, ic)
            });
            (!fails).then_some(ic)
        }));
        run_ends.sort_unstable();
        let fallen_into = jumpdests
            .iter()
            .filter_map(|&(_, ic)| {
                let run_start = run_ends.partition_point(|&end| end < ic).checked_sub(1);
                let run_start = run_start.map_or(0, |i| run_ends[i] + 1);
                (run_start < ic).then_some((ic, run_start))
            })
            .collect();
        Self {
            bytecode,
            source_map,
            pcs,
            ic_pc_map,
            entries,
            branches,
            reverting_runs,
            fallen_into,
            jumps,
            address_pushes,
            falls_through,
            selector_reach: OnceCell::new(),
        }
    }

    /// Returns the instructions whose source elements start in the byte range of `loc`.
    fn instructions_starting_in(
        &self,
        loc: &SourceLocation,
    ) -> impl Iterator<Item = usize> + Clone {
        let source = loc.source_id as i32;
        let start = self
            .entries
            .partition_point(|&(id, offset, _)| (id, offset) < (source, loc.bytes.start));
        let end = self.entries.partition_point(|&(id, offset, _)| {
            (id, offset) <= (source, loc.bytes.start + loc.len())
        });
        self.entries[start..end].iter().map(|&(_, _, instruction)| instruction)
    }

    /// Finds the entry opcode of the source range, preferring code outside a failure stub.
    ///
    /// The entry is the lowest instruction in the range that is not provably reached only from
    /// inside the range. A compiler can lay out blocks that belong to the range before its entry,
    /// such as the cleanup of a failed condition, and only code inside the range reaches those.
    /// Dynamic jumps are not tracked, so an instruction with no known way in, such as the entry of
    /// an internal function, counts as an entry.
    fn simple(&self, item_id: u32, loc: &SourceLocation) -> eyre::Result<ItemAnchor> {
        let candidates = self
            .instructions_starting_in(loc)
            .filter(|&instruction| is_in_source_range(&self.source_map[instruction], loc));
        // Cold validation stubs can precede the statement's main code in the bytecode.
        // A revert statement itself may have only failure-path candidates, so retain the fallback.
        let mut live = candidates
            .clone()
            .filter(|&instruction| !in_reverting_run(&self.reverting_runs, instruction))
            .collect::<Vec<_>>();
        live.sort_unstable();
        let instruction = live
            .iter()
            .copied()
            .find(|&instruction| !self.is_entered_only_from_inside(instruction, loc))
            .or_else(|| live.first().copied())
            .or_else(|| candidates.min());
        ItemAnchor::from_instruction(instruction, self.ic_pc_map, item_id, loc)
    }

    /// Returns whether the taken side of a `require` branch is its failing side.
    ///
    /// A side that starts inside the `require` span is the failing side, because the failure
    /// code carries the span while the passing side continues with the next statement. If
    /// neither side starts inside it, the side that reverts without another conditional branch
    /// is. If both do, the source map cannot tell them apart, and the revert check cannot follow
    /// the failure code's dynamic returns, so the positional default stays.
    fn taken_fails(&self, anchors: &(ItemAnchor, ItemAnchor), loc: &SourceLocation) -> bool {
        self.taken_starts_in(anchors, loc).unwrap_or_else(|| {
            let (fallthrough, taken) = anchors;
            self.fails(taken.instruction) && !self.fails(fallthrough.instruction)
        })
    }

    /// Returns whether the taken side starts inside `loc` and the fallthrough does not, or `None`
    /// when neither does. A fallthrough that starts inside `loc` wins, so the positional default
    /// stays when both do.
    fn taken_starts_in(
        &self,
        (fallthrough, taken): &(ItemAnchor, ItemAnchor),
        loc: &SourceLocation,
    ) -> Option<bool> {
        match (self.starts_in(fallthrough.instruction, loc), self.starts_in(taken.instruction, loc))
        {
            (true, _) => Some(false),
            (false, true) => Some(true),
            (false, false) => None,
        }
    }

    /// Returns whether the jump's own target push is mapped to `loc`, as when a body that is
    /// only a `break`, `continue`, or `leave` becomes the conditional jump itself.
    fn jump_is_body(
        &self,
        (fallthrough, _): &(ItemAnchor, ItemAnchor),
        loc: &SourceLocation,
    ) -> bool {
        let jump = self.pcs.binary_search(&(fallthrough.instruction - 1)).ok();
        jump.is_some_and(|jump| self.starts_in_range(jump - 1, loc))
    }

    /// Returns whether the first instruction at `pc` after any `JUMPDEST`s is mapped inside `loc`.
    fn starts_in(&self, pc: u32, loc: &SourceLocation) -> bool {
        let Ok(mut ic) = self.pcs.binary_search(&pc) else { return false };
        while self.pcs.get(ic).is_some_and(|&p| self.bytecode[p as usize] == opcode::JUMPDEST) {
            ic += 1;
        }
        self.maps_inside(ic, loc)
    }

    /// Returns whether the instruction `ic` is mapped inside `loc`.
    fn maps_inside(&self, ic: usize, loc: &SourceLocation) -> bool {
        self.source_map.get(ic).is_some_and(|element| is_within_source_span(element, loc))
    }

    /// Returns whether the code at `pc` reverts without another conditional branch or other halt.
    ///
    /// Follows static `PUSH target; JUMP` hops, which compilers use to share revert blocks.
    fn fails(&self, pc: u32) -> bool {
        let last = self.trace(pc).last().map(|&ic| self.bytecode[self.pcs[ic] as usize]);
        matches!(last, Some(opcode::REVERT | opcode::INVALID))
    }

    /// Returns whether the true arm of a ternary is the fallthrough of its jump.
    ///
    /// A successor with code mapped inside one arm's span is that arm, because the arms carry their
    /// own spans while the join point carries the enclosing expression's. An arm without code, such
    /// as a literal already on the stack, has no successor of its own, so the other arm decides.
    /// If neither arm has code, or the successors give conflicting answers, the positional default
    /// stays: the true arm is the jump target.
    fn true_arm_falls_through(
        &self,
        (fallthrough, taken): &(ItemAnchor, ItemAnchor),
        arms: &TernaryArms,
    ) -> bool {
        let holds = |pc, arm| self.block_maps_inside(pc, arm);
        let true_fallthrough = holds(fallthrough.instruction, &arms.true_arm);
        let true_taken = holds(taken.instruction, &arms.true_arm);
        let false_fallthrough = holds(fallthrough.instruction, &arms.false_arm);
        let false_taken = holds(taken.instruction, &arms.false_arm);
        let falls_through =
            (true_fallthrough && !true_taken) || (false_taken && !false_fallthrough);
        let is_taken = (true_taken && !true_fallthrough) || (false_fallthrough && !false_taken);
        falls_through && !is_taken
    }

    /// Returns whether an instruction of the block at `pc` is mapped inside `loc`. The block runs
    /// to the first jump or halt, so it covers the entry code of an arm, which can start with
    /// instructions mapped to the enclosing expression. An arm that falls into the join point
    /// also scans the code after it, which is mapped outside both arms.
    fn block_maps_inside(&self, pc: u32, loc: &SourceLocation) -> bool {
        let Ok(start) = self.pcs.binary_search(&pc) else { return false };
        for (ic, &next) in self.pcs.iter().enumerate().skip(start) {
            if self.source_map.get(ic).is_some_and(|element| is_within_source_span(element, loc)) {
                return true;
            }
            if matches!(
                self.bytecode[next as usize],
                opcode::JUMP
                    | opcode::JUMPI
                    | opcode::STOP
                    | opcode::RETURN
                    | opcode::REVERT
                    | opcode::INVALID
                    | opcode::SELFDESTRUCT
            ) {
                break;
            }
        }
        false
    }

    /// Finds the entry of a function.
    ///
    /// Compilers map the entry `JUMPDEST` to exactly the function's span, so it is preferred over
    /// the lowest instruction in the span, which can belong to a body block laid out before the
    /// entry. The entry is the exact-span instruction that code outside the function jumps to,
    /// which excludes the function's exit label and inlined code. A public function can have two
    /// such instructions, its ABI wrapper and its body. The wrapper falls through into the body,
    /// which internal calls jump to, so the body runs on both paths and is preferred. Falls back
    /// to [`Self::simple`] when there is none, as for inlined constructors and fallbacks, and for
    /// functions that only their own modifier wrapper jumps to, such as with solc via-IR and the
    /// optimizer.
    fn function(
        &self,
        item_id: u32,
        loc: &SourceLocation,
        reach: &Reach<'_>,
    ) -> eyre::Result<Anchored> {
        let source = loc.source_id as i32;
        let start = self
            .entries
            .partition_point(|&(id, offset, _)| (id, offset) < (source, loc.bytes.start));
        let candidates = self.entries[start..]
            .iter()
            .take_while(|&&(id, offset, _)| (id, offset) == (source, loc.bytes.start))
            .map(|&(_, _, instruction)| instruction)
            .filter(|&instruction| {
                self.source_map[instruction].length() == loc.len()
                    && self.is_jumped_to_from_outside(instruction, loc)
            })
            .collect::<Vec<_>>();
        // The lowest candidate can fall through into a later one.
        let entry = candidates.iter().copied().min().map(|lowest| {
            candidates
                .iter()
                .copied()
                .filter(|&instruction| self.falls_through_into(lowest, instruction))
                .min()
                .unwrap_or(lowest)
        });
        match entry {
            Some(_) => self.unshared(
                ItemAnchor::from_instruction(entry, self.ic_pc_map, item_id, loc)?,
                loc,
                reach,
            ),
            None => self.simple_unshared(item_id, loc, reach),
        }
    }

    /// Like [`Self::simple`], but fails for code that external functions run without reaching
    /// the function of `loc`.
    ///
    /// The optimizer merges identical code of different functions, such as the body of an
    /// internal function with the body of an external one that does not call it. The merged code
    /// maps to one of them and runs for all, so its hits are no function's own count. They count
    /// when every selector that enters the code is one of a function that `reaches` the function
    /// of `loc`, as when several external functions call the same internal one.
    fn simple_unshared(
        &self,
        item_id: u32,
        loc: &SourceLocation,
        reach: &Reach<'_>,
    ) -> eyre::Result<Anchored> {
        self.unshared(self.simple(item_id, loc)?, loc, reach)
    }

    /// Returns the anchor, or fails when external functions that do not reach the function of
    /// `loc` enter its code, as [`Self::simple_unshared`] describes. The hits of such code count
    /// without the most that those functions can add: the executions of their dispatcher checks
    /// that jump. That is exact when they did not run.
    fn unshared(
        &self,
        anchor: ItemAnchor,
        loc: &SourceLocation,
        reach: &Reach<'_>,
    ) -> eyre::Result<Anchored> {
        let Ok(ic) = self.pcs.binary_search(&anchor.instruction) else {
            return Ok((anchor, vec![]));
        };
        let foreign = self
            .selectors_reaching(ic)
            .iter()
            .copied()
            .filter(|&selector| !(reach.selector)(selector, loc))
            .collect::<Vec<_>>();
        // A function with no one else's selector in its way keeps its hits, even when it is the
        // only one that enters.
        if self.selectors_reaching(ic).len() <= 1 || foreign.is_empty() {
            return Ok((anchor, vec![]));
        }
        // Jumps that enter the code from a function that cannot run its function count each
        // entry, so that the other functions' calls that never reach the code are not subtracted.
        let entries = self.guard_entries(ic, loc, reach).or_else(|| self.foreign_entries(&foreign));
        entries.map(|entries| (anchor, entries)).ok_or_else(|| {
            eyre::eyre!(
                "the code of {loc} is shared by external functions that do not call its function"
            )
        })
    }

    /// Returns the jumps that enter the block of the instruction `ic` from functions that cannot
    /// run the function that holds `loc`, as a shared revert stub is entered by the guard of each
    /// function that reverts. The executions of these jumps are not the function's. Returns
    /// `None` when something else enters the block, such as a fall-through, a return address,
    /// the dispatcher, or code that no function holds, or when a jump's executions cannot be
    /// counted.
    fn guard_entries(
        &self,
        ic: usize,
        loc: &SourceLocation,
        reach: &Reach<'_>,
    ) -> Option<Vec<(u32, bool)>> {
        let start = self.block_start(ic).ok()?;
        let start_ic = self.pcs.binary_search(&start).ok()?;
        if self.falls_through[start_ic] {
            return None;
        }
        let range = |pushes: &[(u32, usize)]| {
            let first = pushes.partition_point(|&(target, _)| target < start);
            first
                ..first + pushes[first..].iter().take_while(|&&(target, _)| target == start).count()
        };
        let (jumps, pushes) =
            (&self.jumps[range(&self.jumps)], &self.address_pushes[range(&self.address_pushes)]);
        if jumps.len() != pushes.len() || jumps.is_empty() {
            return None;
        }
        let reach_state = self.selector_reach.get()?;
        let mut entries = Vec::new();
        for &(_, push) in jumps {
            let element = self.source_map.get(push + 1)?;
            let source = element.index()? as usize;
            let bytes = element.offset()..element.offset() + element.length();
            if reach_state.contracts.get(&element.index_i32())
                == Some(&(element.offset(), element.length()))
            {
                return None;
            }
            let push_pc = self.pcs[push] as usize;
            let jump = push_pc + (self.bytecode[push_pc] - opcode::PUSH0) as usize + 1;
            if (reach.span)(source, &bytes, loc)? {
                // A jump in code that other functions also run enters for them too.
                if self.selectors_reaching(push + 1).iter().any(|&s| !(reach.selector)(s, loc)) {
                    return None;
                }
            } else {
                match self.bytecode.get(jump)? {
                    &opcode::JUMPI if self.bytecode.get(jump + 1) != Some(&opcode::JUMPDEST) => {
                        entries.push((jump as u32, true));
                    }
                    &opcode::JUMP => entries.push((jump as u32, false)),
                    _ => return None,
                }
            }
        }
        Some(entries)
    }

    /// Returns the conditional jumps of the dispatcher checks of the `foreign` selectors, or
    /// `None` when one of them has no check that counts its calls.
    ///
    /// A call of a foreign function enters a block at most once, so the executions of its check
    /// that jump bound how often it ran the block, also when it reaches the block through a
    /// conditional path.
    fn foreign_entries(&self, foreign: &[[u8; 4]]) -> Option<Vec<(u32, bool)>> {
        let reach = self.selector_reach.get()?;
        foreign.iter().map(|selector| Some((*reach.checks.get(selector)?, true))).collect()
    }

    /// Returns the selectors of the external functions that can run the instruction `ic`.
    ///
    /// A block is run by the selectors whose dispatcher checks jump to it, and by the blocks that
    /// static jumps and falling through lead to from those. Return addresses and dynamic jumps
    /// are not followed, which can only leave a selector out, and the code that pushes a constant
    /// that looks like an address is not mistaken for a jump.
    fn selectors_reaching(&self, ic: usize) -> &[[u8; 4]] {
        let reach = self.selector_reach.get_or_init(|| self.compute_selector_reach());
        reach.block_of.get(ic).map_or(&[], |&block| &reach.selectors[block])
    }

    fn compute_selector_reach(&self) -> SelectorReach {
        // Block 0 is the code before the first `JUMPDEST`.
        let mut block_of = Vec::with_capacity(self.pcs.len());
        let mut block_starts = vec![0];
        for (ic, &pc) in self.pcs.iter().enumerate() {
            if self.bytecode.get(pc as usize) == Some(&opcode::JUMPDEST) {
                block_starts.push(ic);
            }
            block_of.push(block_starts.len() - 1);
        }
        let block_at = |pc: u32| {
            let ic = self.pcs.binary_search(&pc).ok()?;
            (self.bytecode.get(pc as usize) == Some(&opcode::JUMPDEST)).then(|| block_of[ic])
        };
        // The largest source element of each source is the whole contract.
        let mut contracts = FxHashMap::<i32, (u32, u32)>::default();
        for element in self.source_map {
            let span = contracts.entry(element.index_i32()).or_default();
            if element.length() > span.1 {
                *span = (element.offset(), element.length());
            }
        }
        let mut selector_ids = FxHashMap::<[u8; 4], u32>::default();
        let mut selectors = Vec::new();
        let mut successors = vec![Vec::new(); block_starts.len()];
        let mut reached = vec![Vec::<u32>::new(); block_starts.len()];
        let mut checks = FxHashMap::<[u8; 4], u32>::default();
        for &(target, push) in &self.jumps {
            let (Some(to), Some(&from)) = (block_at(target), block_of.get(push)) else { continue };
            let selector = self.selector_of(push, &contracts);
            match selector {
                Some(selector) => {
                    let id = *selector_ids.entry(selector).or_insert_with(|| {
                        selectors.push(selector);
                        selectors.len() as u32 - 1
                    });
                    if !reached[to].contains(&id) {
                        reached[to].push(id);
                    }
                    let push_pc = self.pcs[push] as usize;
                    let jump = push_pc + (self.bytecode[push_pc] - opcode::PUSH0) as usize + 1;
                    if self.bytecode.get(jump) == Some(&opcode::JUMPI)
                        && self.bytecode.get(jump + 1) != Some(&opcode::JUMPDEST)
                    {
                        checks.insert(selector, jump as u32);
                    }
                }
                None => successors[from].push(to),
            }
        }
        for (block, &start) in block_starts.iter().enumerate().skip(1) {
            if self.falls_through.get(start).copied().unwrap_or_default() {
                successors[block - 1].push(block);
            }
        }
        let mut pending =
            (0..reached.len()).filter(|&b| !reached[b].is_empty()).collect::<Vec<_>>();
        while let Some(block) = pending.pop() {
            for &next in &successors[block] {
                let mut changed = false;
                for id in reached[block].clone() {
                    if !reached[next].contains(&id) {
                        reached[next].push(id);
                        changed = true;
                    }
                }
                if changed {
                    pending.push(next);
                }
            }
        }
        SelectorReach {
            block_of,
            checks,
            contracts,
            selectors: reached
                .into_iter()
                .map(|ids| ids.into_iter().map(|id| selectors[id as usize]).collect())
                .collect(),
        }
    }

    /// Returns the selector that the instruction `push` checks, when it pushes the target of a
    /// dispatcher's selector check, as in `PUSH4 <selector> EQ PUSH2 <target> JUMPI`. The compiler
    /// maps the dispatcher to no source or to the whole contract. The jumps of a fallback and of
    /// other code that no selector selects are not selector checks, and neither are comparisons
    /// with a constant inside a function.
    fn selector_of(&self, push: usize, contracts: &FxHashMap<i32, (u32, u32)>) -> Option<[u8; 4]> {
        let opcode_at =
            |ic: usize| self.pcs.get(ic).and_then(|&pc| self.bytecode.get(pc as usize)).copied();
        let element = self.source_map.get(push)?;
        let dispatcher = element.index().is_none()
            || contracts.get(&element.index_i32()) == Some(&(element.offset(), element.length()));
        if push < 2
            || opcode_at(push - 1) != Some(opcode::EQ)
            || opcode_at(push - 2) != Some(opcode::PUSH4)
            || !dispatcher
        {
            return None;
        }
        let selector_pc = *self.pcs.get(push - 2)? as usize;
        self.bytecode.get(selector_pc + 1..selector_pc + 5)?.try_into().ok()
    }

    /// Returns whether at most one of the jumps to the `JUMPDEST` at `pc` is one that `enters`
    /// accepts. The dispatcher's jumps are mapped to no source or to the whole contract, so one of
    /// them cannot tell a function's code from the code of another function that the optimizer
    /// merged with it, which the jump of every selector enters.
    fn entered_once(&self, pc: u32, enters: &dyn Fn(usize) -> bool) -> bool {
        let start = self.address_pushes.partition_point(|&(target, _)| target < pc);
        self.address_pushes[start..]
            .iter()
            .take_while(|&&(target, _)| target == pc)
            .filter(|&&(_, push)| enters(push))
            .count()
            <= 1
    }

    /// Returns whether the block that holds the instruction `ic` is entered once, as
    /// [`Self::entered_once`].
    fn block_entered_once(&self, ic: usize, enters: &dyn Fn(usize) -> bool) -> bool {
        match self.block_start(ic) {
            Ok(pc) => self.entered_once(pc, enters),
            Err(entered_once) => entered_once,
        }
    }

    /// Returns the program counter of the `JUMPDEST` that starts the block of the instruction
    /// `ic`, since an instruction that does not start a block sits in the straight line from it.
    /// Otherwise returns whether the block is entered once, which no known jump contradicts when
    /// the straight line ends in a halt or jump before `ic`.
    fn block_start(&self, ic: usize) -> Result<u32, bool> {
        for before in (0..=ic).rev() {
            let Some(&pc) = self.pcs.get(before) else { return Err(false) };
            match self.bytecode.get(pc as usize) {
                Some(&opcode::JUMPDEST) => return Ok(pc),
                Some(
                    &(opcode::JUMP
                    | opcode::STOP
                    | opcode::RETURN
                    | opcode::REVERT
                    | opcode::INVALID
                    | opcode::SELFDESTRUCT),
                ) if before < ic => return Err(true),
                Some(_) => {}
                None => return Err(false),
            }
        }
        Err(true)
    }

    /// Returns whether execution can fall through from `from` into the `JUMPDEST` `to`.
    fn falls_through_into(&self, from: usize, to: usize) -> bool {
        self.fallen_into
            .binary_search_by_key(&to, |&(jumpdest, _)| jumpdest)
            .is_ok_and(|i| (self.fallen_into[i].1..to).contains(&from))
    }

    /// Returns whether every known way into `instruction` comes from an instruction mapped inside
    /// `loc`, and there is at least one. The known ways in are falling through and a push of its
    /// address, which is a static jump or a return address. A push takes the source element
    /// given by [`Self::push_element`]. Unmapped instructions, such as the `JUMPDEST` that a
    /// compiler puts before a loop body, belong to the block they lead, so the ways into that block
    /// count.
    fn is_entered_only_from_inside(&self, instruction: usize, loc: &SourceLocation) -> bool {
        let inside = |element: &SourceElement| is_in_source_range(element, loc);
        let (mut any, mut all) = (false, true);
        let mut ic = instruction;
        loop {
            if let Some(pc) = self.ic_pc_map.get(ic as u32) {
                let start = self.address_pushes.partition_point(|&(target, _)| target < pc);
                for element in self.address_pushes[start..]
                    .iter()
                    .take_while(|&&(target, _)| target == pc)
                    .filter_map(|&(_, push)| self.push_element(push))
                {
                    any = true;
                    all &= inside(element);
                }
            }
            let Some(prev) = ic.checked_sub(1) else {
                // Execution starts at the first instruction.
                return false;
            };
            if !self.falls_through.get(ic).copied().unwrap_or(false) {
                break;
            }
            match self.source_map.get(prev) {
                Some(element) if element.index().is_none() => ic = prev,
                element => {
                    any = true;
                    all &= element.is_some_and(inside);
                    break;
                }
            }
        }
        any && all
    }

    /// Returns whether a static jump mapped outside `loc` targets `instruction`.
    fn is_jumped_to_from_outside(&self, instruction: usize, loc: &SourceLocation) -> bool {
        let Some(pc) = self.ic_pc_map.get(instruction as u32) else { return false };
        self.jump_pushes_to(pc)
            .filter_map(|push| self.push_element(push))
            .any(|element| !is_within_source_span(element, loc))
    }

    fn jump_pushes_to(&self, pc: u32) -> impl Iterator<Item = usize> + '_ {
        let start = self.jumps.partition_point(|&(target, _)| target < pc);
        self.jumps[start..]
            .iter()
            .take_while(move |&&(target, _)| target == pc)
            .map(|&(_, push)| push)
    }

    /// Returns the source element that places the push `push`. An unmapped push, such as the
    /// jump out of an `if` arm, belongs to the code it sits in, so it takes the element of the
    /// nearest mapped instruction that falls through into it. A push with no such instruction has
    /// no place and gives no evidence.
    fn push_element(&self, push: usize) -> Option<&SourceElement> {
        let mut ic = push;
        loop {
            let element = self.source_map.get(ic)?;
            if element.index().is_some() {
                return Some(element);
            }
            if !self.falls_through.get(ic).copied().unwrap_or(false) {
                return None;
            }
            ic -= 1;
        }
    }

    /// Returns the jumps that enter the fallthrough of a branch from elsewhere, as `(pc,
    /// conditional)`, such as the back edge of a loop whose head the branch falls into, or a
    /// `continue` that jumps to the code after the `if`. Their executions are not the
    /// fallthrough's, but its hits count them. Fails when the entries cannot be told apart: the
    /// branch's own jump targets the fallthrough, or a conditional jump's own fallthrough is a
    /// `JUMPDEST` that others can enter. The branch then keeps its anchors without a discount.
    fn fallthrough_entries(
        &self,
        (fallthrough, _): &(ItemAnchor, ItemAnchor),
    ) -> eyre::Result<Vec<(u32, bool)>> {
        let pc = fallthrough.instruction;
        if self.bytecode.get(pc as usize) != Some(&opcode::JUMPDEST) {
            return Ok(Vec::new());
        }
        self.jump_pushes_to(pc)
            .map(|push| {
                let jump = self.pcs.get(push + 1).copied().unwrap_or_default();
                let conditional = self.bytecode[jump as usize] == opcode::JUMPI;
                ensure!(
                    jump != pc - 1
                        && (!conditional
                            || self.bytecode.get(jump as usize + 1) != Some(&opcode::JUMPDEST)),
                    "fallthrough entries cannot be told apart"
                );
                Ok((jump, conditional))
            })
            .collect()
    }

    /// Finds the fallthrough and taken anchors of a branch.
    ///
    /// `exact` matches only the jump mapped to exactly `loc`, so ternaries skip nested decisions.
    /// Otherwise the last matching jump wins, preferring one mapped outside `nested`, the code
    /// of the branch's body, which holds the jumps of nested branches and loops.
    fn branch(
        &self,
        item_id: u32,
        loc: &SourceLocation,
        exact: bool,
        nested: Option<&SourceLocation>,
    ) -> eyre::Result<(ItemAnchor, ItemAnchor)> {
        let mut own = None;
        let mut anchors = None;
        for &(ic, next_pc, immediate) in &self.branches {
            let matches = if exact {
                self.source_map.get(ic + 1).is_some_and(|jump| {
                    jump.index() == Some(loc.source_id as u32)
                        && jump.offset() == loc.bytes.start
                        && jump.length() == loc.len()
                })
            } else {
                is_in_source_range(&self.source_map[ic], loc)
            };
            if matches {
                let found = ItemAnchor::from_branch(item_id, next_pc, immediate)?;
                // Generated branch code can contain later jumps mapped to the ternary span.
                if exact {
                    return Ok(found);
                }
                if nested.is_none_or(|nested| !self.maps_inside(ic + 1, nested)) {
                    own = Some(found);
                } else {
                    anchors = Some(found);
                }
            }
        }
        own.or(anchors).ok_or_else(|| eyre::eyre!("Could not detect branches in source: {}", loc))
    }

    /// Finds the anchor that counts the entries into an arm of an `if` that has no code of its
    /// own, from the edge of the conditional jump that enters it, as `gcov` counts arcs.
    ///
    /// The `if`'s jump is the only one mapped inside the statement but outside its arms, which
    /// hold the jumps of nested branches. Fails when the side that enters the arm is ambiguous
    /// (see [`Self::then_is_taken`]), or when the fallthrough can be entered other than by falling
    /// through, so that its hits do not split the jump's.
    fn if_edge(
        &self,
        item_id: u32,
        path_id: u32,
        loc: &SourceLocation,
        arms: &IfArms,
        callee_calls: &dyn Fn(&SourceLocation) -> u32,
    ) -> Option<EdgeAnchor> {
        // The statement's span ends before the `;` that a jump's source element can include.
        let in_condition = |element: &SourceElement| {
            is_in_source_range(element, loc)
                && !is_in_source_range(element, &arms.then_arm)
                && arms.else_arm.as_ref().is_none_or(|arm| !is_in_source_range(element, arm))
        };
        let mut jumps = self
            .branches
            .iter()
            .filter(|&&(ic, ..)| self.source_map.get(ic + 1).is_some_and(in_condition))
            .collect::<Vec<_>>();
        // A condition that the optimizer proved has no jump, so the arm runs whenever the `if`
        // does.
        if jumps.is_empty() {
            return self.if_entry(item_id, path_id, arms, callee_calls);
        }
        // A check in the condition, such as an array bounds, enum, or call check, cannot enter an
        // arm, unless it is the only jump, as when the arm is a shared `revert`. One side of a
        // check leads to a failure, whether the check jumps to it or, as solc's legacy pipeline
        // emits it, around it. The failure starts in the condition, or in no source at all, as
        // Solar's shared panic block does. A side of the `if`'s own jump can fail too, when the
        // code after the `if` or its loop reverts. That code is mapped outside the `if`, or with
        // Solar to no source, but the `if`'s own jump is mapped to the whole statement, while a
        // check's is mapped to the expression it guards.
        let fails_in_condition = |pc: u32, unmapped: bool| {
            let Ok(mut ic) = self.pcs.binary_search(&pc) else { return false };
            while self.pcs.get(ic).is_some_and(|&p| self.bytecode[p as usize] == opcode::JUMPDEST) {
                ic += 1;
            }
            self.source_map.get(ic).is_some_and(|element| {
                (unmapped && element.index().is_none()) || in_condition(element)
            }) && self.fails(pc)
        };
        if jumps.len() > 1 {
            jumps.retain(|&&(ic, jump, immediate)| {
                let is_check = self
                    .source_map
                    .get(ic + 1)
                    .is_some_and(|element| element.offset() != loc.bytes.start);
                !fails_in_condition(jump as u32 + 1, is_check)
                    && jump_destination(immediate)
                        .is_ok_and(|target| !fails_in_condition(target, is_check))
            });
        }
        let &[&(_, jump, immediate)] = jumps.as_slice() else { return None };
        let anchors = ItemAnchor::from_branch(item_id, jump, immediate).ok()?;
        let (fallthrough, taken) = &anchors;
        let pc = fallthrough.instruction;
        let pushes = |pushes: &[(u32, usize)]| {
            pushes.partition_point(|&(target, _)| target <= pc)
                - pushes.partition_point(|&(target, _)| target < pc)
        };
        // A push of its address that no jump consumes, such as a return address, can enter it.
        let op = self.bytecode.get(pc as usize)?;
        if *op == opcode::JUMPDEST && pushes(&self.address_pushes) != pushes(&self.jumps) {
            return None;
        }
        let entries = self.fallthrough_entries(&anchors).ok()?;
        let arm_is_taken = self.then_is_taken(&anchors, arms)? ^ (path_id == 1);
        Some(if arm_is_taken {
            (taken.clone(), Some(jump as u32), entries)
        } else {
            (fallthrough.clone(), None, entries)
        })
    }

    /// Finds the anchor of an arm of an `if` that has no code of its own and whose condition has
    /// no conditional jump, from the first instruction of a function that it calls and the
    /// compiler inlined. The function's entry is not that instruction: other callers can jump to
    /// it.
    ///
    /// Without a jump there is no edge to count, so the inlined body must be the arm's alone: a
    /// single run of code mapped to the function. A function that is inlined at several places,
    /// or an overloaded name, leaves the arm unanchored, as does an arm without a called function.
    /// A run that only the arm can enter when it is the only call site is not provable from the
    /// source map, so a call that the compiler removed along with its arm can borrow the run of
    /// another call to the same function.
    fn if_entry(
        &self,
        item_id: u32,
        path_id: u32,
        arms: &IfArms,
        callee_calls: &dyn Fn(&SourceLocation) -> u32,
    ) -> Option<EdgeAnchor> {
        let (arm, callees, other) = match path_id {
            0 => (&arms.then_arm, &arms.then_callees, &arms.else_callees),
            _ => (arms.else_arm.as_ref()?, &arms.else_callees, &arms.then_callees),
        };
        // Arms that call the same function share its run, so it cannot tell which one kept it.
        let [callee] = callees.as_slice() else { return None };
        // A run that another call can supply, as when the `if` sits in a function that nothing
        // calls, is not the arm's.
        if callee_calls(callee) != 1 {
            return None;
        }
        if other
            .iter()
            .any(|other| (other.source_id, &other.bytes) == (callee.source_id, &callee.bytes))
        {
            return None;
        }
        let body = self
            .instructions_starting_in(callee)
            .filter(|&ic| {
                self.starts_in_range(ic, callee)
                    && self.source_map[ic].length() != callee.len()
                    && self.source_map[ic].offset() < callee.bytes.end
            })
            .collect::<Vec<_>>();
        // The overflow check's failure stub can follow the run. A function that only fails has
        // nothing but the stub, which is then its run.
        let live = body
            .iter()
            .copied()
            .filter(|&ic| !in_reverting_run(&self.reverting_runs, ic))
            .collect::<Vec<_>>();
        let body = if live.is_empty() { body } else { live };
        let (&first, &last) = (body.iter().min()?, body.iter().max()?);
        // Code between the first and last instruction that is mapped elsewhere belongs to another
        // copy or a nested call.
        if !(first..=last).all(|ic| {
            self.source_map.get(ic).is_some_and(|element| {
                element.index().is_none() || is_in_source_range(element, callee)
            })
        }) {
            return None;
        }
        // The run is entered once per arm. A first instruction that a later jump returns to, such
        // as a loop header, runs more often than the arm, even behind unmapped `JUMPDEST`s. A jump
        // from before it only enters the run when it is the dispatcher's, which is mapped to no
        // source or to the whole contract, and not another function's call or a merged copy.
        let enters = |push: usize| {
            self.source_map.get(push).is_some_and(|element| {
                element.index().is_none()
                    || (element.index() == Some(arm.source_id as u32)
                        && element.offset() <= arm.bytes.start
                        && element.offset() + element.length() >= arm.bytes.end)
            })
        };
        let mut ic = first;
        loop {
            let pc = *self.pcs.get(ic)?;
            if self.bytecode.get(pc as usize) == Some(&opcode::JUMPDEST) {
                let start = self.address_pushes.partition_point(|&(target, _)| target < pc);
                if self.address_pushes[start..]
                    .iter()
                    .take_while(|&&(target, _)| target == pc)
                    .any(|&(_, push)| push >= ic || !enters(push))
                    || !self.entered_once(pc, &enters)
                {
                    return None;
                }
            }
            match ic.checked_sub(1) {
                Some(prev)
                    if self.source_map.get(prev).is_some_and(|e| e.index().is_none())
                        && self.pcs.get(prev).is_some_and(|&p| {
                            self.bytecode.get(p as usize) == Some(&opcode::JUMPDEST)
                        }) =>
                {
                    ic = prev
                }
                _ => break,
            }
        }
        if !self.block_entered_once(first, &enters) {
            return None;
        }
        let anchor =
            ItemAnchor::from_instruction(Some(first), self.ic_pc_map, item_id, arm).ok()?;
        Some((anchor, None, Vec::new()))
    }

    /// Returns whether the taken side of an `if`'s jump enters its then arm, or `None` when the
    /// sides cannot be told apart.
    ///
    /// The code that each side runs alone, before it joins the other's, decides when an arm has
    /// code there, including the code of the functions that the arm calls by name, which a
    /// compiler can inline. An arm that is the jump itself is the taken side. An arm without code
    /// is entered by the side that does not reach the next statement of the block, such as the loop
    /// exit of a `break` or the increment of a `continue`, but only when the sides never meet and
    /// the other side does not reach that statement either: a side that carries a value into the
    /// join point, as with `if (c) { x = 2; }`, meets the other side's code.
    fn then_is_taken(&self, anchors: &(ItemAnchor, ItemAnchor), arms: &IfArms) -> Option<bool> {
        let (fallthrough, taken) =
            (self.trace(anchors.0.instruction), self.trace(anchors.1.instruction));
        let shared = |ic: &usize| fallthrough.contains(ic) && taken.contains(ic);
        let alone = |trace: &[usize]| trace.iter().copied().take_while(|ic| !shared(ic)).count();
        let (fallthrough_alone, taken_alone) =
            (&fallthrough[..alone(&fallthrough)], &taken[..alone(&taken)]);
        let taken_enters = |arm: &SourceLocation, callees: &[SourceLocation]| {
            let holds = |trace: &[usize]| {
                trace.iter().any(|&ic| {
                    self.starts_in_range(ic, arm)
                        || callees.iter().any(|callee| self.starts_in_range(ic, callee))
                })
            };
            match (holds(fallthrough_alone), holds(taken_alone)) {
                (false, true) => Some(true),
                (true, false) => Some(false),
                _ => None,
            }
        };
        let then_taken = taken_enters(&arms.then_arm, &arms.then_callees);
        let else_taken = arms
            .else_arm
            .as_ref()
            .and_then(|arm| taken_enters(arm, &arms.else_callees))
            .map(|taken| !taken);
        match (then_taken, else_taken) {
            (Some(then), Some(other)) if then != other => return None,
            (Some(taken), _) | (None, Some(taken)) => return Some(taken),
            (None, None) => {}
        }
        // An arm that is only a `break` or `continue` can become the jump itself.
        let is_body = |arm| self.jump_is_body(anchors, arm);
        match (is_body(&arms.then_arm), arms.else_arm.as_ref().is_some_and(is_body)) {
            (true, false) => return Some(true),
            (false, true) => return Some(false),
            (true, true) => return None,
            (false, false) => {}
        }
        let meet = fallthrough.len() > fallthrough_alone.len();
        if arms.else_arm.is_some() || self.has_own_code(&arms.then_arm) || meet {
            return None;
        }
        let after = arms.after.as_ref()?;
        let starts_after = |trace: &[usize]| {
            trace
                .iter()
                .find(|&&ic| self.bytecode[self.pcs[ic] as usize] != opcode::JUMPDEST)
                .is_some_and(|&ic| self.starts_in_range(ic, after))
        };
        let reaches_after =
            |trace: &[usize]| trace.iter().any(|&ic| self.starts_in_range(ic, after));
        match (starts_after(&fallthrough), starts_after(&taken)) {
            (true, false) if !reaches_after(&taken) => Some(true),
            (false, true) if !reaches_after(&fallthrough) => Some(false),
            _ => None,
        }
    }

    /// Returns the instructions that run from `pc` up to the first conditional jump, dynamic jump,
    /// or halt, following static `PUSH target; JUMP` hops.
    fn trace(&self, pc: u32) -> Vec<usize> {
        let mut trace = Vec::new();
        let mut next = self.pcs.binary_search(&pc).ok();
        // Bounds a cycle of static jumps.
        for _ in 0..MAX_TRACE_HOPS {
            let mut push = None;
            while let Some(ic) = next {
                let Some(&pc) = self.pcs.get(ic) else { return trace };
                trace.push(ic);
                next = Some(ic + 1);
                match self.bytecode[pc as usize] {
                    opcode::JUMP => {
                        next = push.and_then(|target| self.pcs.binary_search(&target).ok());
                        break;
                    }
                    opcode::JUMPI
                    | opcode::STOP
                    | opcode::RETURN
                    | opcode::REVERT
                    | opcode::INVALID
                    | opcode::SELFDESTRUCT => return trace,
                    op @ opcode::PUSH1..=opcode::PUSH4 => {
                        let immediate = &self.bytecode[pc as usize + 1..];
                        let len = (op - opcode::PUSH0) as usize;
                        push = jump_destination(&immediate[..len]).ok();
                    }
                    _ => push = None,
                }
            }
            if next.is_none() {
                break;
            }
        }
        trace
    }

    /// Returns whether the instruction `ic` is mapped to the byte range of `loc`, as
    /// [`Self::simple`] matches, which tolerates a statement's span ending before its `;`.
    fn starts_in_range(&self, ic: usize, loc: &SourceLocation) -> bool {
        self.source_map.get(ic).is_some_and(|element| is_in_source_range(element, loc))
    }

    /// Returns whether an instruction mapped inside `loc` runs only when `loc` does. The pushes
    /// that feed a conditional jump do not: they run with the jump, even when its target is the
    /// body of a `break` or `continue`.
    fn has_own_code(&self, loc: &SourceLocation) -> bool {
        self.instructions_starting_in(loc).any(|ic| {
            self.starts_in_range(ic, loc)
                && self.branches.binary_search_by_key(&ic, |&(ic, ..)| ic).is_err()
        })
    }

    /// A declaration label can recover an erased call when its sole external edge is
    /// mapped inside the caller. An indexed direct jump or fallthrough from any instruction
    /// that can continue qualifies. A marked return from outside the callee makes it ambiguous.
    fn unique_callee_entry(&self, item_id: u32, hint: &UniqueCallee) -> Option<ItemAnchor> {
        let callee = &hint.callee;
        let key = (callee.source_id as i32, callee.bytes.start);
        let start = self.entries.partition_point(|&(source, offset, _)| (source, offset) < key);
        let mut labels = self.entries[start..]
            .iter()
            .take_while(|&&(source, offset, _)| (source, offset) == key)
            .filter_map(|&(_, _, ic)| {
                let pc = *self.pcs.get(ic)?;
                (pc != 0
                    && self.bytecode.get(pc as usize) == Some(&opcode::JUMPDEST)
                    && self.source_map[ic].length() == callee.len()
                    && self.has_caller_entry(ic, pc, hint))
                .then_some(pc)
            });
        let instruction = labels.next()?;
        labels.next().is_none().then_some(ItemAnchor { item_id, instruction })
    }

    fn has_caller_entry(&self, ic: usize, pc: u32, hint: &UniqueCallee) -> bool {
        let jumps = self.jump_pushes_to(pc).map(|push| push + 1);
        let fallthrough = self.falls_through[ic].then(|| ic - 1);
        let mut from_caller = false;
        for predecessor in jumps.chain(fallthrough) {
            let Some(element) = self.source_map.get(predecessor) else { return false };
            if is_within_source_span(element, &hint.callee) {
                continue;
            }
            if from_caller
                || element.jump() == Jump::Out
                || element.length() == 0
                || !is_within_source_span(element, &hint.caller)
            {
                return false;
            }
            from_caller = true;
        }
        from_caller
    }

    /// An alias-only function has no instructions for some of its statements. Its unique normal
    /// return proves those statements completed. Require an exact declaration location at the
    /// entry, an explicit function-exit marker mapped to the declaration or the closing brace, and
    /// a pure return stub; never infer hits for inlined or aborting code.
    fn alias_return(&self, item_id: u32, function: &SourceLocation) -> Option<ItemAnchor> {
        let exact = |element: &SourceElement| {
            element.index() == Some(function.source_id as u32)
                && element.offset() == function.bytes.start
                && element.length() == function.len()
        };
        let closing_brace = |element: &SourceElement| {
            element.index() == Some(function.source_id as u32)
                && element.offset() == function.bytes.end.saturating_sub(1)
                && element.length() == 1
        };
        let mut returns = Vec::new();
        for (ic, (pc, instruction)) in InstIter::new(self.bytecode).with_pc().enumerate() {
            if instruction.opcode.get() != opcode::JUMPDEST
                || !self.source_map.get(ic).is_some_and(exact)
            {
                continue;
            }
            for (relative, (offset, instruction)) in
                InstIter::new(&self.bytecode[pc..]).with_pc().enumerate().take(32)
            {
                match instruction.opcode.get() {
                    opcode::JUMPDEST if relative == 0 => {}
                    opcode::PUSH0
                    | opcode::PUSH1..=opcode::PUSH32
                    | opcode::DUP1..=opcode::DUP16
                    | opcode::SWAP1..=opcode::SWAP16
                    | opcode::POP => {}
                    opcode::JUMP => {
                        if self.source_map.get(ic + relative).is_some_and(|element| {
                            (exact(element) || closing_brace(element))
                                && element.jump() == Jump::Out
                        }) {
                            returns.push(pc + offset);
                        }
                        break;
                    }
                    _ => break,
                }
            }
        }
        let [pc] = returns.as_slice() else { return None };
        Some(ItemAnchor { item_id, instruction: (*pc).try_into().ok()? })
    }

    /// A shared revert has no unique body location. Recover its controlling edge only when a
    /// single decision matches the condition and exactly one successor emits the resolved error.
    /// Payload matching determines polarity; source order and compiler identity do not.
    fn revert_guard(
        &self,
        item_id: u32,
        guard: &super::RevertGuard,
    ) -> Option<(ItemAnchor, Option<u32>)> {
        let loc = &guard.condition;
        let mut decisions = self.branches.iter().filter(|&&(ic, _, _)| {
            self.source_map.get(ic + 1).is_some_and(|jump| {
                jump.index() == Some(loc.source_id as u32)
                    && jump.offset() == loc.bytes.start
                    && jump.length() == loc.len()
            })
        });
        let &(_, jump_pc, immediate) = decisions.next()?;
        if decisions.next().is_some() || self.bytecode.get(jump_pc + 1) == Some(&opcode::JUMPDEST) {
            return None;
        }
        let (fallthrough, taken) = ItemAnchor::from_branch(item_id, jump_pc, immediate).ok()?;
        let rejects = |pc| constant_revert_selector(self.bytecode, pc) == Some(guard.selector);
        match (rejects(fallthrough.instruction as usize), rejects(taken.instruction as usize)) {
            (true, false) if self.continues_after(taken.instruction as usize, guard) => {
                Some((fallthrough, None))
            }
            (false, true) if self.continues_after(fallthrough.instruction as usize, guard) => {
                Some((taken, Some(jump_pc.try_into().ok()?)))
            }
            _ => None,
        }
    }

    /// The other successor must positively reach the source continuation in this same function.
    /// An unsupported error stub is unknown, not evidence for the opposite branch's polarity.
    fn continues_after(&self, start: usize, guard: &super::RevertGuard) -> bool {
        for (ic, (_, instruction)) in InstIter::new(self.bytecode)
            .with_pc()
            .enumerate()
            .skip_while(|(_, (pc, _))| *pc < start)
            .take(32)
        {
            match instruction.opcode.get() {
                opcode::JUMP
                | opcode::JUMPI
                | opcode::REVERT
                | opcode::INVALID
                | opcode::STOP
                | opcode::RETURN
                | opcode::SELFDESTRUCT
                | opcode::CALL
                | opcode::STATICCALL
                | opcode::DELEGATECALL
                | opcode::CALLCODE => return false,
                _ => {}
            }
            if self.source_map.get(ic).is_some_and(|element| {
                element.index() == Some(guard.function.source_id as u32)
                    && element.offset() >= guard.statement.bytes.end
                    && element.offset() >= guard.function.bytes.start
                    && element
                        .offset()
                        .checked_add(element.length())
                        .is_some_and(|end| end <= guard.function.bytes.end)
            }) {
                return true;
            }
        }
        false
    }
}

/// Recognizes a constant four-byte error payload in a small straight-line stub. Memory and the
/// incoming stack are unknown: only bytes explicitly stored by this stub can establish a selector.
/// Calls, branches, dynamic data, and unsupported operations deliberately leave it unrecognized.
fn constant_revert_selector(bytecode: &[u8], pc: usize) -> Option<[u8; 4]> {
    let mut stack = Vec::<U256>::new();
    let mut memory = [None; 64];
    for (_, inst) in InstIter::new(bytecode.get(pc..)?).with_pc().take(32) {
        match inst.opcode.get() {
            opcode::JUMPDEST => {}
            opcode::PUSH0 => stack.push(U256::ZERO),
            opcode::PUSH1..=opcode::PUSH32 => stack.push(U256::from_be_slice(inst.immediate)),
            opcode::DUP1..=opcode::DUP16 => {
                let depth = usize::from(inst.opcode.get() - opcode::DUP1) + 1;
                stack.push(*stack.get(stack.len().checked_sub(depth)?)?);
            }
            opcode::SWAP1..=opcode::SWAP16 => {
                let depth = usize::from(inst.opcode.get() - opcode::SWAP1) + 1;
                let top = stack.len().checked_sub(1)?;
                let other = top.checked_sub(depth)?;
                stack.swap(top, other);
            }
            opcode::SHL => {
                let shift = stack.pop()?;
                let value = stack.pop()?;
                stack.push(if shift < U256::from(256) {
                    value << shift.to::<usize>()
                } else {
                    U256::ZERO
                });
            }
            opcode::MSTORE => {
                let offset = usize::try_from(stack.pop()?).ok()?;
                let value = stack.pop()?.to_be_bytes::<32>();
                for (dest, byte) in
                    memory.get_mut(offset..offset.checked_add(32)?)?.iter_mut().zip(value)
                {
                    *dest = Some(byte);
                }
            }
            opcode::REVERT => {
                let offset = usize::try_from(stack.pop()?).ok()?;
                if stack.pop()? != U256::from(4) {
                    return None;
                }
                let bytes = memory.get(offset..offset.checked_add(4)?)?;
                return Some([bytes[0]?, bytes[1]?, bytes[2]?, bytes[3]?]);
            }
            _ => return None,
        }
    }
    None
}

/// Returns whether `instruction` is in one of the ordered, disjoint `runs`.
fn in_reverting_run(runs: &[Range<usize>], instruction: usize) -> bool {
    let next = runs.partition_point(|run| run.end <= instruction);
    runs.get(next).is_some_and(|run| run.contains(&instruction))
}

/// Calculates whether `element` is entirely inside the span of `location`.
fn is_within_source_span(element: &SourceElement, location: &SourceLocation) -> bool {
    element.index_i32() == location.source_id as i32
        && element.offset() >= location.bytes.start
        && element
            .offset()
            .checked_add(element.length())
            .is_some_and(|end| end <= location.bytes.end)
}

/// Calculates whether `element` is within the range of the target `location`.
fn is_in_source_range(element: &SourceElement, location: &SourceLocation) -> bool {
    // Source IDs must match.
    let source_ids_match = element.index_i32() == location.source_id as i32;
    if !source_ids_match {
        return false;
    }

    // Needed because some source ranges in the source map mark the entire contract...
    let is_within_start = element.offset() >= location.bytes.start;
    if !is_within_start {
        return false;
    }

    let start_of_ranges = location.bytes.start.max(element.offset());
    let end_of_ranges =
        (location.bytes.start + location.len()).min(element.offset() + element.length());
    start_of_ranges <= end_of_ranges
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CoverageItem;
    use foundry_compilers::artifacts::sourcemap;

    /// Returns the `(instruction, jump)` of each anchor of the branches of the given kinds at the
    /// given source offsets, each spanning 20 bytes. Branch `n` has items `2n` and `2n + 1` for
    /// its paths 0 and 1.
    fn branch_anchors(
        bytecode: &[u8],
        starts: &[(u32, BranchKind)],
        source_map: &str,
    ) -> Vec<(u32, Option<u32>)> {
        let anchors = find_branch_anchors(bytecode, starts, source_map);
        anchors
            .anchors
            .iter()
            .enumerate()
            .map(|(index, anchor)| {
                assert_eq!(anchor.item_id as usize, index);
                (anchor.instruction, anchors.jumps.get(&index).copied())
            })
            .collect()
    }

    fn find_branch_anchors(
        bytecode: &[u8],
        starts: &[(u32, BranchKind)],
        source_map: &str,
    ) -> ItemAnchors {
        let items = starts
            .iter()
            .enumerate()
            .flat_map(|(branch_id, &(start, _))| {
                (0..2).map(move |path_id| CoverageItem {
                    kind: CoverageItemKind::Branch {
                        branch_id: branch_id as u32,
                        path_id,
                        is_first_opcode: false,
                    },
                    loc: location(start..start + 20),
                    anchor_loc: None,
                    hits: 0,
                })
            })
            .collect();
        let kinds = starts
            .iter()
            .enumerate()
            .map(|(id, (_, kind))| (id as u32, kind.clone()))
            .collect::<Vec<_>>();
        let analysis = SourceAnalysis::for_test(items, kinds);
        let source_map = sourcemap::parse(source_map).unwrap();
        let ic_pc_map = IcPcMap::new(bytecode);
        find_anchors(bytecode, &source_map, &ic_pc_map, &analysis, &[])
    }

    fn require_anchors(
        bytecode: &[u8],
        starts: &[u32],
        source_map: &str,
    ) -> Vec<(u32, Option<u32>)> {
        let starts = starts.iter().map(|&start| (start, BranchKind::Require)).collect::<Vec<_>>();
        branch_anchors(bytecode, &starts, source_map)
    }

    #[test]
    fn require_paths_follow_the_failing_side() {
        // `cond; PUSH dest; JUMPI`, then the continuation or the revert.
        let solc = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        let solar = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            6,
            opcode::JUMPI,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
        ];
        // Both sides revert, so the layout is ambiguous and the fallthrough is path 0.
        let both_revert = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
        ];
        // The taken side branches again before it can revert.
        let taken_branches = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            6,
            opcode::JUMPI,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            14,
            opcode::JUMPI,
            opcode::STOP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
        ];
        for (bytecode, expected) in [
            (&solc[..], [(5, None), (8, Some(4))]),
            (&solar[..], [(6, Some(4)), (5, None)]),
            (&both_revert[..], [(5, None), (8, Some(4))]),
            (&taken_branches[..], [(5, None), (6, Some(4))]),
        ] {
            let count = InstIter::new(bytecode).count();
            // Only the condition and the jump belong to the require.
            let source_map = format!("10:20:0;;;50:5:0{}", ";".repeat(count - 4));
            assert_eq!(require_anchors(bytecode, &[10], &source_map), expected);
        }
    }

    #[test]
    fn require_paths_prefer_the_source_map() {
        // The success path of solc's `require(c, "m"); revert Foo();` reaches a straight-line
        // revert, while the failure code encodes the message through a dynamic jump. The failing
        // side is the one that starts inside the require.
        let solc = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            7,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::JUMP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
        ];
        // Solar's cold block follows an unmapped `JUMPDEST` and is not provably reverting.
        let solar = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            6,
            opcode::JUMPI,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::JUMP,
        ];
        for (bytecode, source_map, expected) in [
            (&solc[..], "10:20:0;;;;;;50:13:0;;;", [(5, None), (7, Some(4))]),
            // Both sides start inside the span, as for `require(c, E(1)); assembly { invalid() }`.
            (&solc[..], "10:20:0;;;;;;;;;", [(5, None), (7, Some(4))]),
            // An element that starts inside the span but extends past it is not inside.
            (&solc[..], "10:20:0;;;15:40:0;;;50:13:0;;;", [(7, Some(4)), (5, None)]),
            (&solar[..], "10:20:0;;;50:5:0;-1:-1:-1;10:20:0;", [(6, Some(4)), (5, None)]),
        ] {
            assert_eq!(require_anchors(bytecode, &[10], source_map), expected);
        }
    }

    #[test]
    fn yul_if_paths_follow_the_body() {
        // `cond; PUSH dest; JUMPI`, then the body or the code after the `if`. The `if` spans bytes
        // 10..30 and its body 20..30.
        let body_falls_through = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            7,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        let body_is_taken = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            6,
            opcode::JUMPI,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::POP,
        ];
        let kind = BranchKind::YulIf(SourceLocation {
            source_id: 0,
            contract_name: "T".into(),
            bytes: 20..30,
            lines: 1..2,
        });
        for (bytecode, source_map, expected) in [
            (&body_falls_through[..], "10:20:0;;;22:5:0;;50:5:0;", [(5, None), (7, Some(4))]),
            // Solar can place the body at the jump target, behind an unmapped `JUMPDEST`.
            (&body_is_taken[..], "10:20:0;;;50:5:0;-1:-1:-1;22:5:0;", [(6, Some(4)), (5, None)]),
            // Without a single side in the body, path 0 is the fallthrough.
            (&body_falls_through[..], "10:20:0;;;50:5:0;;50:5:0;", [(5, None), (7, Some(4))]),
            (&body_falls_through[..], "10:20:0;;;22:5:0;;22:5:0;", [(5, None), (7, Some(4))]),
            (&body_is_taken[..], "10:20:0;;;50:5:0;-1:-1:-1;50:5:0;", [(5, None), (6, Some(4))]),
        ] {
            assert_eq!(branch_anchors(bytecode, &[(10, kind.clone())], source_map), expected);
        }
    }

    #[test]
    fn yul_if_jump_only_body_is_the_taken_side() {
        // A body that is only a `continue` becomes the conditional jump itself, so neither side
        // starts in the body. The `if` spans bytes 10..30 and its body 22..30.
        let kind = BranchKind::YulIf(SourceLocation {
            source_id: 0,
            contract_name: "T".into(),
            bytes: 22..30,
            lines: 1..2,
        });
        let bytecode = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            7,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        for (source_map, expected) in [
            // The jump's push is mapped to the `continue`, inside the body.
            ("12:5:0;25:2:0;12:5:0;50:5:0;;50:5:0;", [(7, Some(4)), (5, None)]),
            // The push is mapped to the condition, so the positional default stays.
            ("12:5:0;;;50:5:0;;50:5:0;", [(5, None), (7, Some(4))]),
        ] {
            assert_eq!(branch_anchors(&bytecode, &[(10, kind.clone())], source_map), expected);
        }
    }

    #[test]
    fn yul_if_takes_its_own_jump() {
        // An outer `if` whose body holds another conditional jump. The `if` spans bytes 10..30 and
        // its body 22..30. The outer jump is at pc 4 and the nested one at pc 9.
        let bytecode = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            12,
            opcode::JUMPI,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            11,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::JUMPDEST,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        let kind = BranchKind::YulIf(SourceLocation {
            source_id: 0,
            contract_name: "T".into(),
            bytes: 22..30,
            lines: 1..2,
        });
        for (source_map, expected) in [
            // The nested jump is mapped inside the body, so the condition's jump is the `if`'s.
            ("12:5:0;;;25:2:0;;;26:3:0;;50:5:0;", [(5, None), (12, Some(4))]),
            // Without a jump outside the body, the last jump is the `if`'s.
            ("22:5:0;;;25:2:0;;;26:3:0;;50:5:0;", [(10, None), (11, Some(9))]),
        ] {
            assert_eq!(branch_anchors(&bytecode, &[(10, kind.clone())], source_map), expected);
        }
    }

    #[test]
    fn yul_if_counts_entries_into_a_shared_fallthrough() {
        // An `if` whose body starts at a loop head. The `if` spans bytes 10..30 and its body
        // 22..30. The jump at pc 10 either returns to the head, which the `if` falls into, or
        // leaves the loop.
        let kind = BranchKind::YulIf(SourceLocation {
            source_id: 0,
            contract_name: "T".into(),
            bytes: 22..30,
            lines: 1..2,
        });
        let bytecode = |back_edge, jump| {
            [
                opcode::PUSH1,
                0,
                opcode::PUSH1,
                11,
                opcode::JUMPI,
                opcode::JUMPDEST,
                opcode::PUSH1,
                0,
                opcode::PUSH1,
                back_edge,
                jump,
                opcode::JUMPDEST,
                opcode::STOP,
            ]
        };
        let source_map = "12:5:0;;;25:2:0;;;;;;50:5:0;";
        let find =
            |bytecode: [u8; 13]| find_branch_anchors(&bytecode, &[(10, kind.clone())], source_map);
        // The back edge's executions are not the `if`'s, and both paths discount them.
        let anchors = find(bytecode(5, opcode::JUMP));
        assert_eq!(
            anchors.anchors.iter().map(|anchor| anchor.instruction).collect::<Vec<_>>(),
            [5, 11]
        );
        assert_eq!(anchors.jumps.get(&1), Some(&4));
        assert_eq!(anchors.entries.get(&0), Some(&vec![(10, false)]));
        assert_eq!(anchors.entries.get(&1), Some(&vec![(10, false)]));
        // A conditional jump back to the head counts its taken executions, unless its own
        // fallthrough is a `JUMPDEST`, which others can enter.
        let anchors = find(bytecode(5, opcode::JUMPI));
        assert_eq!(anchors.anchors.len(), 2);
        assert!(anchors.entries.is_empty());
        let conditional = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            12,
            opcode::JUMPI,
            opcode::JUMPDEST,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            5,
            opcode::JUMPI,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        let anchors = find_branch_anchors(&conditional, &[(10, kind.clone())], source_map);
        assert_eq!(anchors.entries.get(&0), Some(&vec![(10, true)]));
        // A jump elsewhere leaves the fallthrough unshared.
        let anchors = find(bytecode(11, opcode::JUMP));
        assert_eq!(anchors.anchors.len(), 2);
        assert!(anchors.entries.is_empty());
    }

    #[test]
    fn yul_if_body_at_the_jump_target_with_a_shared_skip_label() {
        // Solar's layout of `if c { ...; if d { break } continue }`. The body is the jump target,
        // behind a `JUMPDEST` mapped to the whole `if` (bytes 10..30, its body 22..30). The skip
        // side is an unmapped `JUMPDEST` that the body's own conditional jump also targets.
        let bytecode = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            9,
            opcode::JUMPI,
            opcode::JUMPDEST,
            opcode::PUSH1,
            0,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::DUP1,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            5,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::STOP,
        ];
        let kind = BranchKind::YulIf(SourceLocation {
            source_id: 0,
            contract_name: "T".into(),
            bytes: 22..30,
            lines: 1..2,
        });
        let source_map = "12:5:0;;;-1:-1:-1;50:5:0;;10:20:0;25:2:0;;;;;";
        let anchors = find_branch_anchors(&bytecode, &[(10, kind)], source_map);
        // Path 0 is the jump target, which counts the jump's executions minus the skip side's,
        // and the skip side's hits discount the entries of the body's own jump.
        assert_eq!(
            anchors.anchors.iter().map(|anchor| anchor.instruction).collect::<Vec<_>>(),
            [9, 5]
        );
        assert_eq!(anchors.jumps.get(&0), Some(&4));
        assert_eq!(anchors.entries.get(&0), Some(&vec![(15, true)]));
        assert_eq!(anchors.entries.get(&1), Some(&vec![(15, true)]));
    }

    #[test]
    fn requires_share_a_revert_block() {
        // Both requires jump to the same revert block, the first through a `PUSH; JUMP` stub.
        let bytecode = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            15,
            opcode::JUMPI,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            19,
            opcode::JUMPI,
            opcode::STOP,
            opcode::INVALID,
            opcode::INVALID,
            opcode::INVALID,
            opcode::INVALID,
            opcode::JUMPDEST,
            opcode::PUSH1,
            19,
            opcode::JUMP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
        ];
        // Each require maps its condition and jump. Other code lies outside both spans.
        let source_map = format!(
            "10:20:0;;;40:20:0;;;90:5:0{}",
            ";".repeat(InstIter::new(&bytecode).count() - 7)
        );
        assert_eq!(
            require_anchors(&bytecode, &[10, 40], &source_map),
            [(15, Some(4)), (5, None), (19, Some(9)), (10, None)]
        );
    }

    fn location(bytes: Range<u32>) -> SourceLocation {
        SourceLocation { source_id: 0, contract_name: "T".into(), bytes, lines: 1..2 }
    }

    /// Returns the `(instruction, jump)` of the anchors for the two paths of a ternary spanning
    /// bytes 10..50, with its true arm at 20..30 and its false arm at 35..45.
    fn ternary_anchors(bytecode: &[u8], source_map: &str) -> Vec<(u32, Option<u32>)> {
        let items = (0..2)
            .map(|path_id| CoverageItem {
                kind: CoverageItemKind::Branch { branch_id: 0, path_id, is_first_opcode: false },
                loc: location(10..50),
                anchor_loc: None,
                hits: 0,
            })
            .collect();
        let arms = TernaryArms { true_arm: location(20..30), false_arm: location(35..45) };
        let analysis = SourceAnalysis::for_test(items, vec![(0, BranchKind::Ternary(arms))]);
        let source_map = sourcemap::parse(source_map).unwrap();
        let ic_pc_map = IcPcMap::new(bytecode);
        let anchors = find_anchors(bytecode, &source_map, &ic_pc_map, &analysis, &[]);
        (0..anchors.anchors.len())
            .map(|i| (anchors.anchors[i].instruction, anchors.jumps.get(&i).copied()))
            .collect()
    }

    #[test]
    fn ternary_paths_follow_the_arms() {
        // `cond; PUSH dest; JUMPI`, then the code of the fallthrough arm, then `dest`, which holds
        // the code of the jump target arm.
        let bytecode = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH1,
            0,
            opcode::POP,
            opcode::STOP,
        ];
        // Path 0 is the false arm and path 1 the true arm. `(pc, jump)` is the fallthrough for
        // `(5, None)` and the jump target for `(8, Some(4))`.
        let false_falls_through = [(5, None), (8, Some(4))];
        let true_falls_through = [(8, Some(4)), (5, None)];
        // The jump `10:40` is mapped exactly to the ternary, and the cond to `12:3`.
        // The arms' first instructions map to the enclosing `0:100`, as with solc via-IR, which
        // jumps over the arms' setup code: only a later instruction maps inside the arm.
        for (source_map, expected) in [
            // The true arm is the jump target, as with solc's legacy pipeline.
            ("12:3:0;;10:40:0;36:3:0;;0:100:0;-1:-1:-1;22:3:0;;", false_falls_through),
            // The true arm falls through.
            ("12:3:0;;10:40:0;22:3:0;;0:100:0;-1:-1:-1;36:3:0;;", true_falls_through),
            // Only the entry code of an arm maps inside it, after a first instruction outside it.
            ("12:3:0;;10:40:0;0:100:0;22:3:0;0:100:0;-1:-1:-1;36:3:0;;", true_falls_through),
            // The false arm has no code, as with a literal already on the stack: the fallthrough
            // reaches the join point, so the true arm is the jump target.
            ("12:3:0;;10:40:0;0:100:0;;0:100:0;-1:-1:-1;22:3:0;;", false_falls_through),
            // The same polarity, with the code of the arm that has code on the other side.
            ("12:3:0;;10:40:0;22:3:0;;0:100:0;-1:-1:-1;0:100:0;;", true_falls_through),
            // The true arm has no code and the false arm is the jump target.
            ("12:3:0;;10:40:0;0:100:0;;0:100:0;-1:-1:-1;36:3:0;;", true_falls_through),
            // The true arm has no code and the false arm falls through.
            ("12:3:0;;10:40:0;36:3:0;;0:100:0;-1:-1:-1;0:100:0;;", false_falls_through),
            // Neither arm has code, so the positional default stays.
            ("12:3:0;;10:40:0;0:100:0;;0:100:0;-1:-1:-1;0:100:0;;", false_falls_through),
            // Both successors map inside the same arm, so the positional default stays.
            ("12:3:0;;10:40:0;22:3:0;;0:100:0;-1:-1:-1;22:3:0;;", false_falls_through),
        ] {
            assert_eq!(ternary_anchors(&bytecode, source_map), expected, "{source_map}");
        }
    }

    #[test]
    fn ternary_anchor_rejects_missing_node_mapping() {
        let loc =
            SourceLocation { source_id: 0, contract_name: "T".into(), bytes: 10..30, lines: 1..2 };
        let bytecode = [opcode::PUSH1, 6, opcode::JUMPI, opcode::PUSH1, 7, opcode::JUMPI];
        // A contained inner span must never substitute for the missing outer decision.
        let inner_only = sourcemap::parse("15:5:0;;;").unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &inner_only, &ic_pc_map);
        assert!(index.branch(0, &loc, true, None).is_err());
    }

    fn source_location(start: u32, len: u32) -> SourceLocation {
        SourceLocation {
            source_id: 0,
            contract_name: "T".into(),
            bytes: start..start + len,
            lines: 1..2,
        }
    }

    fn constant_error_stub() -> Vec<u8> {
        vec![
            opcode::PUSH4,
            0xe3,
            0x37,
            0x2e,
            0x2d,
            opcode::PUSH0,
            opcode::MSTORE,
            opcode::PUSH1,
            4,
            opcode::PUSH1,
            28,
            opcode::REVERT,
        ]
    }

    #[test]
    fn shared_revert_guards_use_their_own_incoming_edge() {
        let mut bytecode = vec![
            opcode::PUSH0,
            opcode::ISZERO,
            opcode::PUSH1,
            12,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::ISZERO,
            opcode::PUSH1,
            12,
            opcode::JUMPI,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
        ];
        bytecode.extend(constant_error_stub());
        let text = InstIter::new(&bytecode)
            .enumerate()
            .map(|(ic, _)| match ic {
                0..=3 => "10:10:0",
                4..=7 => "30:10:0",
                8 => "50:10:0",
                _ => "-1:-1:-1",
            })
            .collect::<Vec<_>>()
            .join(";");
        let source_map = sourcemap::parse(&text).unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
        let mut anchors = ItemAnchors::default();
        for (item_id, start) in [(0, 10), (1, 30)] {
            let guard = super::super::RevertGuard {
                condition: source_location(start, 10),
                statement: source_location(start, 10),
                function: source_location(0, 100),
                selector: [0xe3, 0x37, 0x2e, 0x2d],
            };
            let (anchor, jump) = index.revert_guard(item_id, &guard).unwrap();
            anchors.jumps.insert(anchors.anchors.len(), jump.unwrap());
            anchors.anchors.push(anchor);
        }
        let ambiguous_text = InstIter::new(&bytecode)
            .enumerate()
            .map(|(ic, _)| if ic < 8 { "10:10:0" } else { "-1:-1:-1" })
            .collect::<Vec<_>>()
            .join(";");
        let ambiguous_map = sourcemap::parse(&ambiguous_text).unwrap();
        let ambiguous = AnchorIndex::new(&bytecode, &ambiguous_map, &ic_pc_map);
        let guard = super::super::RevertGuard {
            condition: source_location(10, 10),
            statement: source_location(10, 10),
            function: source_location(0, 100),
            selector: [0xe3, 0x37, 0x2e, 0x2d],
        };
        assert!(ambiguous.revert_guard(0, &guard).is_none());
        let mut hit_map = super::super::HitMap::new(alloy_primitives::Bytes::new());
        hit_map.hits(4, 1);
        hit_map.hits(9, 1);
        hit_map.hits(10, 1);
        hit_map.hits(12, 1);
        let hits = anchors
            .hits(&hit_map)
            .map(|(anchor, hits)| (anchor.item_id, hits.get()))
            .collect::<Vec<_>>();
        assert_eq!(hits, vec![(0, 1)], "the shared destination must not cover the other guard");
    }

    #[test]
    fn revert_guard_rejects_ambiguous_payloads_and_decisions() {
        let mut bytecode = vec![opcode::PUSH0, opcode::PUSH1, 16, opcode::JUMPI];
        bytecode.extend(constant_error_stub());
        bytecode.push(opcode::JUMPDEST);
        bytecode.extend(constant_error_stub());
        let text = InstIter::new(&bytecode)
            .enumerate()
            .map(|(ic, _)| if ic < 3 { "10:10:0" } else { "-1:-1:-1" })
            .collect::<Vec<_>>()
            .join(";");
        let source_map = sourcemap::parse(&text).unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
        let guard = super::super::RevertGuard {
            condition: source_location(10, 10),
            statement: source_location(10, 10),
            function: source_location(0, 100),
            selector: [0xe3, 0x37, 0x2e, 0x2d],
        };
        assert!(index.revert_guard(0, &guard).is_none());
        assert!(
            constant_revert_selector(&[opcode::PUSH1, 4, opcode::PUSH0, opcode::REVERT], 0)
                .is_none(),
            "uninitialized memory is unknown"
        );
    }

    #[test]
    fn revert_guard_does_not_treat_unknown_as_the_opposite_path() {
        let mut bytecode = vec![
            opcode::PUSH0,
            opcode::PUSH1,
            19,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::MLOAD,
            opcode::POP,
        ];
        bytecode.extend(constant_error_stub());
        bytecode.push(opcode::JUMPDEST);
        bytecode.extend(constant_error_stub());
        let text = InstIter::new(&bytecode)
            .enumerate()
            .map(|(ic, _)| if ic < 3 { "10:10:0" } else { "-1:-1:-1" })
            .collect::<Vec<_>>()
            .join(";");
        let source_map = sourcemap::parse(&text).unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
        let guard = super::super::RevertGuard {
            condition: source_location(10, 10),
            statement: source_location(10, 40),
            function: source_location(0, 100),
            selector: [0xe3, 0x37, 0x2e, 0x2d],
        };
        assert!(index.revert_guard(0, &guard).is_none());
    }

    fn erased_call_hint(source_id: usize) -> UniqueCallee {
        UniqueCallee {
            caller: SourceLocation { source_id, ..source_location(90, 30) },
            callee: source_location(10, 20),
        }
    }

    #[test]
    fn erased_call_distinguishes_entries_from_completions() {
        let bytecode = [
            opcode::PUSH1,
            4,
            opcode::JUMP,
            opcode::INVALID,
            opcode::JUMPDEST,
            opcode::PUSH1,
            8,
            opcode::JUMP,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        let maps = [
            // Both labels have the function span, but only pc 4 is entered from the caller.
            ("100:10:0;;-1:-1:-1;10:20:0;12:1:0;;10:20:0;12:1:0", 0, Some(4)),
            // An exit label alone cannot stand in for an entry, even if it has the exact span.
            ("100:10:0;;-1:-1:-1;12:1:0;;;10:20:0;12:1:0", 0, None),
            // A return from a helper outside this function is still a completion edge.
            ("100:10:0;100:10:0:o;-1:-1:-1:-;10:20:0;12:1:0;;10:20:0;12:1:0", 0, None),
            // Unknown or overlapping source ranges do not prove an external predecessor.
            ("-1:-1:-1;;;10:20:0;12:1:0;;10:20:0;12:1:0", 0, None),
            ("0:200:0;;-1:-1:-1;10:20:0;12:1:0;;10:20:0;12:1:0", 0, None),
            ("0:0:1;;-1:-1:-1;10:20:0;12:1:0;;10:20:0;12:1:0", 0, None),
            // Native helpers can be called from another source file in the same frame.
            ("100:10:1;;-1:-1:-1;10:20:0;12:1:0;;10:20:0;12:1:0", 1, Some(4)),
        ];
        for (map, caller_source, expected) in maps {
            let source_map = sourcemap::parse(map).unwrap();
            let ic_pc_map = IcPcMap::new(&bytecode);
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert_eq!(
                index
                    .unique_callee_entry(0, &erased_call_hint(caller_source))
                    .map(|a| a.instruction),
                expected,
                "{map}"
            );
        }
    }

    #[test]
    fn erased_tail_call_can_fall_through_into_a_reverting_callee() {
        let bytecode =
            [opcode::PUSH1, 0, opcode::JUMPDEST, opcode::PUSH0, opcode::PUSH0, opcode::REVERT];
        let source_map = sourcemap::parse("100:10:0;10:20:0;12:1:0;;;").unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
        let anchor = index.unique_callee_entry(0, &erased_call_hint(0)).unwrap();
        assert_eq!(anchor.instruction, 2);
    }

    #[test]
    fn erased_call_rejects_two_externally_entered_labels() {
        let bytecode = [
            opcode::PUSH1,
            4,
            opcode::JUMP,
            opcode::INVALID,
            opcode::JUMPDEST,
            opcode::STOP,
            opcode::PUSH1,
            10,
            opcode::JUMP,
            opcode::INVALID,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        let source_map =
            sourcemap::parse("100:10:0;;-1:-1:-1;10:20:0;;100:10:0;;-1:-1:-1;10:20:0;").unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
        assert!(index.unique_callee_entry(0, &erased_call_hint(0)).is_none());
    }

    #[test]
    fn erased_call_rejects_entries_shared_with_other_callers() {
        let bytecode = [
            opcode::PUSH1,
            8,
            opcode::JUMP,
            opcode::INVALID,
            opcode::PUSH1,
            8,
            opcode::JUMP,
            opcode::INVALID,
            opcode::JUMPDEST,
            opcode::STOP,
        ];
        for map in [
            // A jump from the hinted caller cannot disambiguate a shared entry.
            "100:5:0;;-1:-1:-1;130:5:0;;-1:-1:-1;10:20:0;12:1:0",
            // A marked return into the same label also makes it ambiguous.
            "100:5:0;;-1:-1:-1;130:5:0;130:5:0:o;-1:-1:-1:-;10:20:0;12:1:0",
            // The jump itself must be mapped to the caller, even if its push is.
            "100:5:0;130:5:0;-1:-1:-1;12:1:0;;-1:-1:-1;10:20:0;12:1:0",
        ] {
            let source_map = sourcemap::parse(map).unwrap();
            let ic_pc_map = IcPcMap::new(&bytecode);
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert!(index.unique_callee_entry(0, &erased_call_hint(0)).is_none(), "{map}");
        }
    }

    #[test]
    fn alias_statements_require_a_unique_normal_return() {
        let bytecode = [opcode::JUMPDEST, opcode::PUSH1, 42, opcode::SWAP1, opcode::JUMP];
        let source_map = sourcemap::parse("10:20:0;;;10:20:0:o").unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
        let anchor = index.alias_return(0, &source_location(10, 20)).unwrap();
        assert_eq!(anchor.instruction, 4);
        let anchors = ItemAnchors { anchors: vec![anchor], ..Default::default() };
        let uncalled = super::super::HitMap::new(alloy_primitives::Bytes::new());
        assert_eq!(anchors.hits(&uncalled).count(), 0);

        let brace_map = sourcemap::parse("10:20:0;;;29:1:0:o").unwrap();
        let index = AnchorIndex::new(&bytecode, &brace_map, &ic_pc_map);
        assert_eq!(index.alias_return(0, &source_location(10, 20)).unwrap().instruction, 4);
        for other in ["28:1:0:o", "29:2:0:o", "29:1:1:o", "29:1:0:i"] {
            let source_map = sourcemap::parse(&format!("10:20:0;;;{other}")).unwrap();
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert!(index.alias_return(0, &source_location(10, 20)).is_none(), "{other}");
        }
        let brace_entry = sourcemap::parse("10:19:0;;;29:1:0:o").unwrap();
        let index = AnchorIndex::new(&bytecode, &brace_entry, &ic_pc_map);
        assert!(index.alias_return(0, &source_location(10, 20)).is_none());
        for unsupported in
            [opcode::MLOAD, opcode::JUMPI, opcode::CALL, opcode::INVALID, opcode::REVERT]
        {
            let bytecode = [opcode::JUMPDEST, unsupported, opcode::SWAP1, opcode::JUMP];
            let ic_pc_map = IcPcMap::new(&bytecode);
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert!(index.alias_return(0, &source_location(10, 20)).is_none());
        }
    }

    #[test]
    fn statement_anchors_do_not_depend_on_cold_stub_order() {
        let loc =
            SourceLocation { source_id: 0, contract_name: "T".into(), bytes: 10..30, lines: 1..2 };
        for (bytecode, expected) in [
            (
                vec![
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::RETURN,
                ],
                3,
            ),
            (
                vec![
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::RETURN,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                ],
                0,
            ),
            (vec![opcode::PUSH0, opcode::PUSH0, opcode::INVALID], 0),
            (vec![opcode::PUSH0, opcode::PUSH0, opcode::REVERT], 0),
            (
                vec![
                    opcode::PUSH0,
                    opcode::PUSH1,
                    7,
                    opcode::JUMPI,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                    opcode::JUMPDEST,
                    opcode::STOP,
                ],
                0,
            ),
            // A JUMPDEST-led failure stub before the real code is skipped.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::RETURN,
                ],
                4,
            ),
            // Code falling through into the stub's JUMPDEST is not part of the failure run.
            (
                vec![
                    opcode::PUSH0,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                    opcode::JUMPDEST,
                    opcode::STOP,
                ],
                0,
            ),
            // Adjacent JUMPDESTs lead the same failure stub.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                    opcode::JUMPDEST,
                    opcode::STOP,
                ],
                5,
            ),
            // A JUMPDEST-led failure stub is still the fallback when it is the only candidate.
            (vec![opcode::JUMPDEST, opcode::PUSH0, opcode::PUSH0, opcode::REVERT], 0),
        ] {
            let count = InstIter::new(&bytecode).count();
            let source_map =
                sourcemap::parse(&format!("10:20:0{}", ";".repeat(count - 1))).unwrap();
            let ic_pc_map = IcPcMap::new(&bytecode);
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert_eq!(index.simple(0, &loc).unwrap().instruction, expected);
        }
    }

    #[test]
    fn statement_anchor_skips_blocks_reached_only_from_inside() {
        let loc =
            SourceLocation { source_id: 0, contract_name: "T".into(), bytes: 10..30, lines: 1..2 };
        // Code outside the span (`0:100`) jumps over a block that belongs to the span, and which
        // is laid out before the span's entry.
        for (bytecode, source_map, expected) in [
            // The entry falls through from outside, and the earlier block is only jumped to from
            // inside.
            (
                vec![
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;;0:100:0;12:3:0;",
                6,
            ),
            // A return address pushed from inside, before a call, does not make the earlier
            // block an entry.
            (
                vec![
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;;0:100:0;12:3:0;;;",
                6,
            ),
            // A constant that equals a `JUMPDEST` address, but is not a jump or return address, is
            // not a way in: the dynamically entered block stays the anchor.
            (
                vec![
                    opcode::PUSH0,
                    opcode::CALLDATALOAD,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::PUSH0,
                    opcode::MSTORE,
                    opcode::PUSH1,
                    0x20,
                    opcode::PUSH0,
                    opcode::RETURN,
                    opcode::JUMPDEST,
                    opcode::STOP,
                ],
                "0:100:0;;;15:5:0;;;;;;;;;;",
                3,
            ),
            // The entry is jumped to from outside.
            (
                vec![
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;;16:4:0;12:3:0;",
                5,
            ),
            // An unmapped `JUMPDEST` belongs to the block it leads, so it does not make the code
            // after it an entry.
            (
                vec![
                    opcode::PUSH1,
                    7,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;-1:-1:-1;15:5:0;;16:4:0;12:3:0;",
                7,
            ),
            // A jump mapped to a longer span that starts inside the item, as the parent
            // expression's merge label does, does not make the earlier block an entry.
            (
                vec![
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;10:50:0;;16:4:0;10:50:0;",
                5,
            ),
            // A block that is also entered from outside, as a loop head is, stays an entry.
            (
                vec![opcode::JUMPDEST, opcode::JUMPDEST, opcode::PUSH1, 1, opcode::JUMP],
                "0:100:0;12:3:0;15:2:0;;",
                1,
            ),
            (
                vec![
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::STOP,
                    opcode::PUSH1,
                    3,
                    opcode::STOP,
                ],
                "0:100:0;;15:5:0;;12:3:0;;;0:100:0;;",
                3,
            ),
            // An unmapped push belongs to the code it follows, so a join that only an unmapped
            // `PUSH; JUMP` out of the item's own code reaches is not an entry.
            (
                vec![
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;;16:4:0;12:3:0;-1:-1:-1;",
                5,
            ),
            // The same push after code outside the item is a way in from outside.
            (
                vec![
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;;16:4:0;0:100:0;-1:-1:-1;",
                3,
            ),
            // A push from outside to an unmapped `JUMPDEST` makes the block it leads an entry.
            (
                vec![
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;-1:-1:-1;12:3:0;;",
                5,
            ),
            // A block that nothing is known to reach is an entry even when a later block is
            // entered from outside.
            (
                vec![
                    opcode::PUSH1,
                    7,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "0:100:0;;15:5:0;;16:4:0;;17:3:0;;",
                5,
            ),
            // The lowest instruction stays the anchor when nothing is known to reach it, as with
            // a function entered by a dynamic jump.
            (
                vec![opcode::STOP, opcode::JUMPDEST, opcode::PUSH0, opcode::STOP],
                "0:100:0;15:5:0;;",
                1,
            ),
        ] {
            let source_map = sourcemap::parse(source_map).unwrap();
            let ic_pc_map = IcPcMap::new(&bytecode);
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert_eq!(index.simple(0, &loc).unwrap().instruction, expected, "{source_map:?}");
        }
    }

    #[test]
    fn function_anchor_prefers_jumped_to_entry_over_earlier_body_block() {
        let loc =
            SourceLocation { source_id: 0, contract_name: "T".into(), bytes: 10..30, lines: 1..2 };
        // A body block (inner span) is laid out before the entry JUMPDEST (exact span), which a
        // call site jumps to.
        let bytecode = [
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::STOP,
            opcode::PUSH1,
            3,
            opcode::JUMP,
        ];
        let ic_pc_map = IcPcMap::new(&bytecode);
        for (source_map, expected) in [
            // Call site outside the function.
            ("15:5:0;;;10:20:0;;0:100:0;", 3),
            // A same-start but shorter span is not the entry.
            ("15:5:0;;;10:5:0;;0:100:0;", 0),
            // The only jump is inside the function, so the JUMPDEST is its exit.
            ("15:5:0;;;10:20:0;;12:3:0;", 0),
            // An unmapped jump with no mapped code falling into it gives no evidence of a call.
            ("15:5:0;;;10:20:0;;;-1:-1:-1;", 0),
        ] {
            let source_map = sourcemap::parse(source_map).unwrap();
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert_eq!(index.simple(0, &loc).unwrap().instruction, 0);
            assert_eq!(
                index
                    .function(0, &loc, &Reach { selector: &|_, _| false, span: &|_, _, _| None })
                    .unwrap()
                    .0
                    .instruction,
                expected,
                "{source_map:?}"
            );
        }

        // A lower exact-span `JUMPDEST` that nothing jumps to, such as a via-IR return point, and
        // an exact-span failure stub that only the function itself jumps to are not the entry.
        for (bytecode, source_map, expected) in [
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "10:20:0;;;;;;0:100:0;",
                3,
            ),
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMPI,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                ],
                "10:20:0;;;;;;12:3:0;;0:100:0;",
                4,
            ),
            // An unmapped jump belongs to the code it follows: inside the function it is not a
            // call from outside, so the lowest instruction stays the anchor.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "15:5:0;;;10:20:0;;;12:3:0;;-1:-1:-1;",
                0,
            ),
            // After code outside the function it is a call from outside.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "15:5:0;;;10:20:0;;;0:100:0;;-1:-1:-1;",
                3,
            ),
            // A public function's ABI wrapper (jumped to by the dispatcher) falls into its body
            // (jumped to by internal calls), which is the anchor that runs on both paths.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::POP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMP,
                    opcode::PUSH1,
                    3,
                    opcode::JUMP,
                ],
                "10:20:0;;;;;;0:100:0;;;",
                3,
            ),
            // A `JUMPI` to a failure stub does not end the run, so the wrapper still falls into
            // the body.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    13,
                    opcode::JUMPI,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMP,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                ],
                "10:20:0;;;;;;0:100:0;;;;10:20:0;;;",
                4,
            ),
            // A `JUMPI` to other code ends the run, as with `&&` and `||` join blocks, so the
            // lowest candidate does not fall into a tail shared with other code.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    4,
                    opcode::JUMPI,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMP,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                ],
                "10:20:0;;;;;;0:100:0;;;",
                0,
            ),
            // A `JUMPI` to a block that jumps to a failure stub, such as an optimized panic helper
            // call, does not end the run either.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    13,
                    opcode::JUMPI,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMP,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    17,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::PUSH0,
                    opcode::REVERT,
                ],
                "10:20:0;;;;;;0:100:0;;;;-1:-1:-1;;;;;;",
                4,
            ),
            // An unmapped helper `JUMP`, such as an ABI decoder returning to the wrapper, does not
            // end the run, but a mapped `JUMP` does.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMP,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                ],
                "10:20:0;;-1:-1:-1;10:20:0;;;0:100:0;;;",
                4,
            ),
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMP,
                    opcode::PUSH1,
                    4,
                    opcode::JUMP,
                ],
                "10:20:0;;12:3:0;10:20:0;;;0:100:0;;;",
                0,
            ),
            // An exact-span block that other code jumps to, as an optimizer-merged exit, is not
            // preferred when no other candidate falls through into it.
            (
                vec![
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::JUMP,
                    opcode::JUMPDEST,
                    opcode::PUSH0,
                    opcode::JUMPDEST,
                    opcode::STOP,
                    opcode::PUSH1,
                    0,
                    opcode::JUMP,
                    opcode::PUSH1,
                    5,
                    opcode::JUMP,
                ],
                "10:20:0;;;12:3:0;;10:20:0;;0:100:0;;;",
                0,
            ),
        ] {
            let source_map = sourcemap::parse(source_map).unwrap();
            let ic_pc_map = IcPcMap::new(&bytecode);
            let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
            assert_eq!(
                index
                    .function(0, &loc, &Reach { selector: &|_, _| false, span: &|_, _, _| None })
                    .unwrap()
                    .0
                    .instruction,
                expected
            );
        }

        // An exact-span instruction that nothing jumps to is not an entry, as in an inlined
        // constructor whose exact span only marks its trailing cleanup.
        let bytecode = [opcode::PUSH0, opcode::POP, opcode::PUSH0, opcode::POP, opcode::STOP];
        let source_map = sourcemap::parse("15:5:0;;10:20:0;;").unwrap();
        let ic_pc_map = IcPcMap::new(&bytecode);
        let index = AnchorIndex::new(&bytecode, &source_map, &ic_pc_map);
        assert_eq!(
            index
                .function(0, &loc, &Reach { selector: &|_, _| false, span: &|_, _, _| None })
                .unwrap()
                .0
                .instruction,
            0
        );
    }

    /// Returns the `(instruction, jump)` of the anchors for the paths of an `if` spanning bytes
    /// 10..70, with its then arm at 40..60 and, if given, its else arm at 61..69.
    fn if_anchors(bytecode: &[u8], source_map: &str, else_arm: bool) -> Vec<(u32, Option<u32>)> {
        let anchors = find_if_anchors(bytecode, source_map, else_arm);
        (0..anchors.anchors.len())
            .map(|i| (anchors.anchors[i].instruction, anchors.jumps.get(&i).copied()))
            .collect()
    }

    fn find_if_anchors(bytecode: &[u8], source_map: &str, else_arm: bool) -> ItemAnchors {
        find_if_anchors_after(bytecode, source_map, else_arm, true)
    }

    /// Like [`find_if_anchors`], with the next statement at 80..90 only if `after`.
    fn find_if_anchors_after(
        bytecode: &[u8],
        source_map: &str,
        else_arm: bool,
        after: bool,
    ) -> ItemAnchors {
        find_if_anchors_calling(bytecode, source_map, else_arm, after, None, None)
    }

    /// Like [`find_if_anchors_after`], with the function that each arm calls at the given byte
    /// range.
    fn find_if_anchors_calling(
        bytecode: &[u8],
        source_map: &str,
        else_arm: bool,
        after: bool,
        then_callee: Option<Range<u32>>,
        else_callee: Option<Range<u32>>,
    ) -> ItemAnchors {
        let arms = IfArms {
            then_arm: location(40..60),
            else_arm: else_arm.then(|| location(61..69)),
            after: after.then(|| location(80..90)),
            then_callees: then_callee.into_iter().map(location).collect(),
            else_callees: else_callee.into_iter().map(location).collect(),
        };
        let items = (0..2 - u32::from(!else_arm))
            .map(|path_id| CoverageItem {
                kind: CoverageItemKind::Branch { branch_id: 0, path_id, is_first_opcode: true },
                loc: location(10..70),
                anchor_loc: Some(if path_id == 0 {
                    arms.then_arm.clone()
                } else {
                    arms.else_arm.clone().unwrap()
                }),
                hits: 0,
            })
            .collect();
        let callees =
            arms.then_callees.iter().chain(&arms.else_callees).cloned().collect::<Vec<_>>();
        let mut analysis = SourceAnalysis::for_test(items, vec![(0, BranchKind::If(arms))]);
        for callee in &callees {
            analysis = analysis.with_callee_calls(callee, 1);
        }
        let source_map = sourcemap::parse(source_map).unwrap();
        let ic_pc_map = IcPcMap::new(bytecode);
        find_anchors(bytecode, &source_map, &ic_pc_map, &analysis, &[])
    }

    #[test]
    fn if_arm_without_a_jump_counts_the_run_of_its_function() {
        // The condition has no jump, and the then arm calls the function at 100..110, which the
        // compiler inlined, so its run is the arm's. The first instruction of the run anchors it.
        let anchors = |bytecode: &[u8], source_map| {
            let anchors =
                find_if_anchors_calling(bytecode, source_map, false, false, Some(100..110), None);
            (0..anchors.anchors.len()).map(|i| anchors.anchors[i].instruction).collect::<Vec<_>>()
        };
        // A failure stub after the run, as with an overflow check's panic, is not the run. The
        // `STOP` that ends the run is mapped to the enclosing function at 92..171.
        let run_then_stub = [
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
        ];
        assert_eq!(anchors(&run_then_stub, "102:3:0;;92:79:0;102:3:0;;"), [0]);
        // A function that only fails has nothing but the stub, which is then its run.
        let only_stub = [opcode::PUSH0, opcode::PUSH0, opcode::REVERT];
        assert_eq!(anchors(&only_stub, "102:3:0;;"), [0]);
    }

    #[test]
    fn if_arms_without_code_count_the_jump_edge() {
        // `cond; PUSH exit; JUMPI`, then the code after the `if` and, at `exit`, an epilogue. The
        // `if` is mapped to 10..70, its condition to 12..15, the code after it to 80..85, and the
        // epilogue to the enclosing function, as with a `break` that leaves a loop.
        let after_then_exit = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::RETURN,
        ];
        // The same code with the epilogue first, as when the compiler jumps over it.
        let exit_then_after = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::RETURN,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::STOP,
        ];
        // The arm is the taken edge: its count is the jump's minus the fallthrough's.
        let taken = [(8, Some(4))];
        // The arm is the fallthrough edge: its count is the hits of the instruction after the jump.
        let fallthrough = [(5, None)];
        for (bytecode, source_map, expected) in [
            (&after_then_exit[..], "12:3:0;;10:60:0;80:5:0;;;0:100:0;;", &taken[..]),
            // A jump target push mapped inside the arm runs with the jump, so it is not the arm's.
            (&after_then_exit[..], "12:3:0;45:5:0;10:60:0;80:5:0;;;0:100:0;;", &taken),
            (&exit_then_after[..], "12:3:0;;10:60:0;0:100:0;;;80:5:0;;", &fallthrough),
            // The jump's element can run one byte past the span of an `if` without braces, which
            // ends before the `;`.
            (&after_then_exit[..], "12:3:0;;10:61:0;80:5:0;;;0:100:0;;", &taken),
            // The arm continues a loop at code mapped before the `if`.
            (&after_then_exit[..], "12:3:0;;10:60:0;80:5:0;;;5:3:0;;", &taken),
            // The push is the arm even when both sides reach code after the `if`.
            (&after_then_exit[..], "12:3:0;45:5:0;10:60:0;80:5:0;;;85:5:0;;", &taken),
            // Both sides reach code outside the `if`, so nothing tells the arm from the skip.
            (&after_then_exit[..], "12:3:0;;10:60:0;80:5:0;;;85:5:0;;", &[]),
            // The arm has code of its own, which anchors it as before.
            (&exit_then_after[..], "12:3:0;;10:60:0;45:5:0;;;80:5:0;;", &fallthrough),
        ] {
            assert_eq!(if_anchors(bytecode, source_map, false), expected, "{source_map}");
        }
    }

    #[test]
    fn if_edges_follow_the_arm_with_code() {
        // An else arm with code tells the sides apart, so the then arm without code is the other.
        let bytecode = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::STOP,
        ];
        // Path 0 counts the jump's edge and path 1 anchors on the code of its own.
        assert_eq!(
            if_anchors(&bytecode, "12:3:0;;10:60:0;63:3:0;;;80:5:0;;", true),
            [(8, Some(4)), (5, None)]
        );
        // The else arm is the taken side, so path 0 is the fallthrough.
        assert_eq!(
            if_anchors(&bytecode, "12:3:0;;10:60:0;80:5:0;;;63:3:0;;", true),
            [(5, None), (8, None)]
        );
        // An arm with code on each side decides nothing alone, so nothing is guessed for it.
        assert_eq!(if_anchors(&bytecode, "12:3:0;;10:60:0;63:3:0;;;63:3:0;;", true), [(5, None)]);
    }

    #[test]
    fn if_edges_follow_the_code_of_called_functions() {
        // Neither arm has code of its own: each calls a function that the compiler inlined, so
        // the source map attributes its code to the function. The then arm calls the function at
        // 100..110 and the else arm the one at 120..130.
        let bytecode = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
        ];
        // Each flag makes the arm call the function at 100..110 for the then arm and 120..130 for
        // the else arm.
        let anchors = |source_map, then_calls: bool, else_calls: bool| {
            let anchors = find_if_anchors_calling(
                &bytecode,
                source_map,
                true,
                true,
                then_calls.then_some(100..110),
                else_calls.then_some(120..130),
            );
            (0..anchors.anchors.len())
                .map(|i| (anchors.anchors[i].instruction, anchors.jumps.get(&i).copied()))
                .collect::<Vec<_>>()
        };
        // The taken side runs the then arm's function, so path 0 counts the jump's edge and path 1
        // the fallthrough, however the two are laid out.
        assert_eq!(
            anchors("12:3:0;;10:60:0;125:3:0;;;105:3:0;;;", true, true),
            [(8, Some(4)), (5, None)]
        );
        assert_eq!(
            anchors("12:3:0;;10:60:0;105:3:0;;;125:3:0;;;", true, true),
            [(5, None), (8, Some(4))]
        );
        // One arm's function is enough to tell the sides apart.
        assert_eq!(
            anchors("12:3:0;;10:60:0;125:3:0;;;105:3:0;;;", false, true),
            [(8, Some(4)), (5, None)]
        );
        // Both sides run the same function, so nothing is guessed.
        assert!(anchors("12:3:0;;10:60:0;105:3:0;;;105:3:0;;;", true, false).is_empty());
        // Neither arm calls a function that the code runs.
        assert!(anchors("12:3:0;;10:60:0;125:3:0;;;105:3:0;;;", false, false).is_empty());
        assert!(anchors("12:3:0;;10:60:0;225:3:0;;;205:3:0;;;", true, true).is_empty());
    }

    #[test]
    fn if_edges_are_not_guessed_when_ambiguous() {
        // Without a next statement in the block, as when the `if` ends a loop body, the skip side
        // is not known to reach any code, so a `break` is told apart by its jump target only.
        let after_then_exit = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            8,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::RETURN,
        ];
        let anchors = find_if_anchors_after(
            &after_then_exit,
            "12:3:0;;10:60:0;80:5:0;;;0:100:0;;",
            false,
            false,
        );
        assert!(anchors.anchors.is_empty());

        // The skip side runs code that is mapped to the function, and joins the other side's
        // code, as with `if (c) { x = 2; }` when the constant feeds the join point.
        let joined = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            6,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::STOP,
        ];
        assert!(if_anchors(&joined, "12:3:0;;10:60:0;0:100:0;10:60:0;80:5:0;;", false).is_empty());

        // The fallthrough is a `JUMPDEST` that other code can enter. A static jump to it is
        // discounted from its hits, but a push of its address that no jump consumes, such as a
        // return address, may enter it any number of times.
        let entered = |entry: &[u8]| {
            let mut bytecode = vec![
                opcode::PUSH1,
                0,
                opcode::PUSH1,
                8,
                opcode::JUMPI,
                opcode::JUMPDEST,
                opcode::PUSH0,
                opcode::RETURN,
                opcode::JUMPDEST,
                opcode::PUSH0,
                opcode::STOP,
            ];
            bytecode.extend_from_slice(entry);
            let source_map =
                format!("12:3:0;;10:60:0;0:100:0;;;80:5:0;;;{}", ";".repeat(entry.len()));
            let anchors = find_if_anchors(&bytecode, &source_map, false);
            (anchors.anchors.len(), anchors.entries.get(&0).cloned())
        };
        assert_eq!(entered(&[]), (1, None));
        // `PUSH1 5; JUMP` at pc 11 and 13.
        assert_eq!(entered(&[opcode::PUSH1, 5, opcode::JUMP]), (1, Some(vec![(13, false)])));
        assert_eq!(entered(&[opcode::PUSH1, 5, opcode::PUSH1, 0, opcode::JUMP]), (0, None));
        // A constant that no jump follows is not an entry.
        assert_eq!(entered(&[opcode::PUSH1, 5, opcode::POP]), (1, None));

        // A second jump inside the `if` and outside its arms, as in `if (a && b)`, may enter the
        // arm too.
        let and = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            13,
            opcode::JUMPI,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            13,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::RETURN,
        ];
        assert!(if_anchors(&and, "12:3:0;;12:3:0;;;10:60:0;80:5:0;;;0:100:0;;", false).is_empty());

        // A jump to a failure in the condition, such as an overflow check, cannot enter the arm.
        let checked = [
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            16,
            opcode::JUMPI,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            13,
            opcode::JUMPI,
            opcode::PUSH0,
            opcode::POP,
            opcode::STOP,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::RETURN,
            opcode::JUMPDEST,
            opcode::PUSH0,
            opcode::PUSH0,
            opcode::REVERT,
        ];
        assert_eq!(
            if_anchors(&checked, "12:3:0;;12:3:0;;;10:60:0;80:5:0;;;0:100:0;;;12:3:0;;;", false),
            [(13, Some(9))]
        );

        // A check that jumps around its failure, as solc's legacy pipeline emits an array bounds
        // check, cannot enter the arm either, even when the statement after the `if` reverts, or
        // the arm's side does, as when a `break` leaves a loop that is followed by a revert.
        let jumps_around_check = |next: [u8; 3], arm_end: u8, source_map: &str| {
            let mut bytecode = vec![
                opcode::PUSH1,
                0,
                opcode::PUSH1,
                8,
                opcode::JUMPI,
                opcode::PUSH0,
                opcode::PUSH0,
                opcode::REVERT,
                opcode::JUMPDEST,
                opcode::PUSH1,
                0,
                opcode::PUSH1,
                17,
                opcode::JUMPI,
            ];
            bytecode.extend_from_slice(&next);
            bytecode.extend_from_slice(&[opcode::JUMPDEST, opcode::PUSH0, arm_end]);
            if_anchors(&bytecode, source_map, false)
        };
        let mapped = "12:3:0;;;;;;;;;10:60:0;80:5:0;;;0:100:0;;";
        let next = [opcode::PUSH0, opcode::POP, opcode::STOP];
        let next_reverts = [opcode::PUSH0, opcode::PUSH0, opcode::REVERT];
        assert_eq!(jumps_around_check(next, opcode::RETURN, mapped), [(17, Some(13))]);
        assert_eq!(jumps_around_check(next_reverts, opcode::RETURN, mapped), [(17, Some(13))]);
        assert_eq!(jumps_around_check(next, opcode::REVERT, mapped), [(17, Some(13))]);
        // With Solar, both the check's failure and the revert that the arm's side leads to can be
        // mapped to no source, so only the jumps' own spans tell the check from the `if`'s jump.
        let unmapped = "12:3:0;;;0:0:-1;;;12:3:0;;;10:60:0;80:5:0;;;0:0:-1;;";
        assert_eq!(jumps_around_check(next, opcode::REVERT, unmapped), [(17, Some(13))]);
    }
}
