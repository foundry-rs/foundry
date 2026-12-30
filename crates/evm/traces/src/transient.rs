//! Transient storage accesses, keyed by call and opcode step.

use crate::{
    CallTraceArena, CallTraceStep, DecodedTraceStep, TraceMemberOrder, TracingInspector,
    format_storage_word,
};
use alloy_primitives::{StorageValue, U256, map::U256Map};
use evm2::{
    EvmTypes,
    interpreter::{Interpreter, op},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Accesses in execution order within each trace node.
pub type TransientStorage = BTreeMap<usize, Vec<TransientStorageChange>>;

/// The transient storage opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum TransientStorageChangeReason {
    /// Reads a slot.
    Tload,
    /// Writes a slot.
    Tstore,
}

/// A successful transient access. Persistent storage diffs stay on the trace step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransientStorageChange {
    pub step_idx: usize,
    pub key: U256,
    pub value: StorageValue,
    pub had_value: Option<StorageValue>,
    pub reason: TransientStorageChangeReason,
}

/// Tracks the active call because the last trace node may be a completed child.
#[derive(Clone, Debug, Default)]
pub struct TransientStorageTracer {
    active: Vec<usize>,
    pending: Option<TransientStorageChange>,
    pub changes: TransientStorage,
}

impl TransientStorageTracer {
    pub fn enter_node(&mut self, idx: usize) {
        self.active.push(idx);
    }

    /// Clear a pending step if another inspector stopped the frame before step_end.
    pub fn exit_node(&mut self) {
        self.active.pop();
        self.pending = None;
    }

    /// Capture the operands before the instruction consumes them.
    #[inline]
    pub fn start_step<T: EvmTypes>(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        tracer: &TracingInspector,
    ) {
        let opcode = interp.opcode();
        if !matches!(opcode, op::TLOAD | op::TSTORE) {
            return;
        }
        let Some(&idx) = self.active.last() else { return };
        let Some(node) = tracer.traces().nodes().get(idx) else { return };
        let steps = &node.trace.steps;
        // An opcode filter or trace limit may have skipped this step.
        let Some(step) = steps.last() else { return };
        if step.op.get() != opcode
            || step.pc as usize != interp.pc()
            || step.gas_cost != 0
            || step.status.is_some()
        {
            return;
        }
        let (key, write) = match (opcode, interp.stack().as_slice()) {
            (op::TLOAD, [.., key]) => (*key, None),
            (op::TSTORE, [.., value, key]) => (*key, Some(*value)),
            _ => return,
        };
        let address = interp.message().destination;
        let current = interp.host().state_mut().tload(&address, &key);
        self.pending = Some(TransientStorageChange {
            step_idx: steps.len() - 1,
            key,
            value: write.unwrap_or(current),
            had_value: write.map(|_| current),
            reason: if write.is_some() {
                TransientStorageChangeReason::Tstore
            } else {
                TransientStorageChangeReason::Tload
            },
        });
    }

    #[inline]
    pub fn end_step<T: EvmTypes>(&mut self, interp: &Interpreter<'_, '_, T>) {
        if let Some(change) = self.pending.take()
            && interp.result().is_ok()
            && let Some(&idx) = self.active.last()
        {
            self.changes.entry(idx).or_default().push(change);
        }
    }
}

/// Keep only accesses that survived pauseTracing.
pub(super) fn retain_visible(arena: &CallTraceArena, changes: &mut TransientStorage) {
    changes.retain(|&idx, accesses| {
        let Some(node) = arena.nodes().get(idx) else { return false };
        let mut visible = node
            .ordering
            .iter()
            .filter_map(|item| match item {
                TraceMemberOrder::Step(i) => Some(*i),
                _ => None,
            })
            .peekable();
        accesses.retain(|change| {
            while visible.next_if(|i| *i < change.step_idx).is_some() {}
            visible.peek() == Some(&change.step_idx)
        });
        !accesses.is_empty()
    });
}

/// Keep presentation-only lines out of subsequent renders and serialized traces.
pub(super) fn with_annotations(
    arena: &mut CallTraceArena,
    changes: &TransientStorage,
    render: impl FnOnce(&CallTraceArena) -> String,
) -> String {
    let mut saved = Vec::new();
    annotate(arena, changes, |idx, step_idx, step, pruned| {
        saved.push((idx, step_idx, step.extra.take(), pruned));
    });
    let text = render(arena);
    for (idx, step_idx, extra, pruned) in saved {
        let node = &mut arena.nodes_mut()[idx];
        node.trace.steps[step_idx].extra = extra;
        if pruned {
            node.ordering.clear();
        }
    }
    text
}

/// Show each slot's net change at its last visible write. The trace writer handles nested
/// calls, colors and indentation just as it does for explicitly requested opcode lines.
pub(super) fn annotate(
    arena: &mut CallTraceArena,
    changes: &TransientStorage,
    mut save: impl FnMut(usize, usize, &mut CallTraceStep, bool),
) {
    for (&idx, accesses) in changes {
        let Some(node) = arena.nodes_mut().get_mut(idx) else { continue };
        let pruned = node.ordering.is_empty();
        let mut writes = U256Map::default();
        for change in accesses {
            if let Some(before) = change.had_value
                && before != change.value
                && let Some(step) = node.trace.steps.get(change.step_idx)
                && (pruned || step.decoded().is_none())
            {
                writes.entry(change.key).or_insert((before, change)).1 = change;
            }
        }
        // At the depth limit only restore the net writes, in execution order.
        if pruned {
            node.ordering.extend(accesses.iter().filter_map(|change| {
                let (before, last) = writes.get(&change.key)?;
                (*before != last.value && last.step_idx == change.step_idx)
                    .then_some(TraceMemberOrder::Step(change.step_idx))
            }));
        }
        for (key, (before, last)) in writes {
            if before != last.value {
                let step = &mut node.trace.steps[last.step_idx];
                save(idx, last.step_idx, step, pruned);
                *step.decoded_mut() = DecodedTraceStep::Line(format!(
                    "transient @ {}: {} → {}",
                    format_storage_word(key),
                    format_storage_word(before),
                    format_storage_word(last.value)
                ));
            }
        }
    }
}
