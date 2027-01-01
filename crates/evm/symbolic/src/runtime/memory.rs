use super::*;
use evm2::{
    constants::{EIP7702_MAGIC_BYTES, EIP7702_VERSION, STACK_LIMIT},
    interpreter::opcode::OpCode,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct SymStack(Vec<SymExpr>);

impl SymStack {
    pub(crate) fn push(&mut self, value: SymExpr) -> Result<(), SymbolicError> {
        if self.0.len() >= STACK_LIMIT {
            return Err(SymbolicError::StackOverflow);
        }
        self.0.push(value);
        Ok(())
    }

    pub(crate) fn pop(&mut self) -> Result<SymExpr, SymbolicError> {
        self.0.pop().ok_or(SymbolicError::StackUnderflow)
    }

    pub(crate) fn peek(&self, index_from_top: usize) -> Result<&SymExpr, SymbolicError> {
        let index = self.0.len().checked_sub(index_from_top + 1);
        Ok(&self.0[index.ok_or(SymbolicError::StackUnderflow)?])
    }

    /// Swaps the `n`th and `m`th items from the top, where `n < m`.
    pub(crate) fn exchange(&mut self, n: usize, m: usize) -> Result<(), SymbolicError> {
        let top = self.0.len().checked_sub(1).ok_or(SymbolicError::StackUnderflow)?;
        let other = top.checked_sub(m).ok_or(SymbolicError::StackUnderflow)?;
        self.0.swap(top - n, other);
        Ok(())
    }

    pub(crate) const fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &SymExpr> {
        self.0.iter()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum BoundedCopySize {
    Concrete(usize),
    Symbolic { size: SymExpr, max_size: usize },
}

/// A memory offset with the range that the path keeps it in. What a read or a write at the offset
/// gives is only right on that path.
#[derive(Clone, Debug)]
pub(crate) struct MemoryOffset {
    pub(crate) word: SymExpr,
    pub(crate) minimum: usize,
    pub(crate) maximum: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SymMemory {
    symbolic_writes: Vec<SymbolicMemoryWrite>,
    materialized_size: usize,
    logical_size: Option<SymExpr>,
}

#[derive(Clone, Debug)]
struct SymbolicMemoryWrite {
    offset: SymExpr,
    bytes: SymBytes,
    /// Proven lower bound for the start of a guarded, non-wrapping write.
    minimum_offset: usize,
}

impl SymbolicMemoryWrite {
    fn concrete_offset(&self) -> Option<usize> {
        self.offset.eval().and_then(|offset| usize::try_from(offset).ok())
    }

    fn concrete_end(&self) -> Option<usize> {
        self.concrete_offset()?.checked_add(self.bytes.len())
    }

    fn concrete_byte_index(&self, offset: usize) -> Option<usize> {
        let idx = offset.checked_sub(self.concrete_offset()?)?;
        (idx < self.bytes.len()).then_some(idx)
    }
}

impl SymMemory {
    pub(crate) fn saturating_add_word(cx: &mut SymCx, left: SymExpr, right: SymExpr) -> SymExpr {
        let sum = SymExpr::binop(cx, SymBinOp::Add, left.clone(), right);
        let overflow = SymBoolExpr::cmp_word_expr(cx, SymCmpOp::Ult, &sum, left);
        let max = SymExpr::constant(cx, U256::MAX);
        SymExpr::ite(cx, overflow, max, sum)
    }

    pub(crate) fn size_after_access_word(cx: &mut SymCx, offset: SymExpr, len: usize) -> SymExpr {
        let size = SymExpr::constant(cx, U256::from(len));
        Self::size_after_range_word(cx, offset, size)
    }

    fn size_after_range_word(cx: &mut SymCx, offset: SymExpr, size: SymExpr) -> SymExpr {
        let end = Self::saturating_add_word(cx, offset, size.clone());
        let round = SymExpr::constant(cx, U256::from(31));
        let rounded = Self::saturating_add_word(cx, end, round);
        let mask = SymExpr::constant(cx, !U256::from(31));
        let rounded = SymExpr::binop(cx, SymBinOp::And, rounded, mask);
        let is_empty = SymBoolExpr::eq_word_const(cx, &size, U256::ZERO);
        let zero = SymExpr::zero(cx);
        SymExpr::ite(cx, is_empty, zero, rounded)
    }

    fn size_after_access(offset: usize, len: usize) -> usize {
        offset.checked_add(len).and_then(|end| end.checked_add(31)).unwrap_or(usize::MAX) & !31usize
    }

    fn max_size_word(cx: &mut SymCx, left: SymExpr, right: SymExpr) -> SymExpr {
        if let (Some(left_value), Some(right_value)) = (left.as_const(), right.as_const()) {
            return SymExpr::constant(cx, left_value.max(right_value));
        }
        if left == right {
            return left;
        }
        let condition = SymBoolExpr::cmp_word_expr(cx, SymCmpOp::Ult, &left, right.clone());
        SymExpr::ite(cx, condition, right, left)
    }

    fn expand_to(&mut self, cx: &mut SymCx, size: SymExpr) {
        self.logical_size = Some(match self.logical_size.take() {
            Some(current) => Self::max_size_word(cx, current, size),
            None => size,
        });
    }

    pub(crate) fn store_word_offset(
        &mut self,
        cx: &mut SymCx,
        offset: SymExpr,
        value: SymExpr,
        minimum_offset: usize,
    ) {
        self.store_offset_with(cx, offset, minimum_offset, |cx| value.into_bytes(cx));
    }

    pub(crate) fn store_byte_offset(
        &mut self,
        cx: &mut SymCx,
        offset: SymExpr,
        value: SymExpr,
        minimum_offset: usize,
    ) {
        self.store_offset_with(cx, offset, minimum_offset, |cx| {
            let byte = value.low_byte(cx);
            SymBytes::exprs(cx, vec![byte])
        });
    }

    /// Stores the bytes `bytes` builds at `offset`, building them only when the store happens.
    fn store_offset_with(
        &mut self,
        cx: &mut SymCx,
        offset: SymExpr,
        minimum_offset: usize,
        bytes: impl FnOnce(&mut SymCx) -> SymBytes,
    ) {
        if let Some(offset) = offset.as_const() {
            if let Ok(offset) = usize::try_from(offset) {
                let bytes = bytes(cx);
                self.store_bytes(cx, offset, bytes);
            }
        } else {
            let bytes = bytes(cx);
            self.store_symbolic_bytes(cx, offset, bytes, minimum_offset);
        }
    }

    pub(crate) fn store_bytes(&mut self, cx: &mut SymCx, offset: usize, bytes: SymBytes) {
        if bytes.is_empty() {
            return;
        }
        let size = Self::size_after_access(offset, bytes.len());
        self.materialized_size = self.materialized_size.max(size);
        let size = SymExpr::constant(cx, U256::from(size));
        self.expand_to(cx, size);
        let minimum_offset = offset;
        let offset = SymExpr::constant(cx, U256::from(offset));
        self.symbolic_writes.push(SymbolicMemoryWrite { offset, bytes, minimum_offset });
    }

    fn store_symbolic_bytes(
        &mut self,
        cx: &mut SymCx,
        offset: SymExpr,
        bytes: SymBytes,
        minimum_offset: usize,
    ) {
        if bytes.is_empty() {
            return;
        }
        let size = Self::size_after_access_word(cx, offset.clone(), bytes.len());
        self.expand_to(cx, size);
        self.symbolic_writes.push(SymbolicMemoryWrite { offset, bytes, minimum_offset });
    }

    fn store_symbolic_sized_bytes(
        &mut self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        bytes: SymBytes,
        access_size: SymExpr,
    ) {
        let MemoryOffset { word: offset, minimum: minimum_offset, .. } = offset;
        if !bytes.is_empty() {
            if let Some(offset) = offset.eval().and_then(|offset| usize::try_from(offset).ok()) {
                let size = Self::size_after_access(offset, bytes.len());
                self.materialized_size = self.materialized_size.max(size);
            }
            self.symbolic_writes.push(SymbolicMemoryWrite {
                offset: offset.clone(),
                bytes,
                minimum_offset,
            });
        }
        let size = Self::size_after_range_word(cx, offset, access_size);
        self.expand_to(cx, size);
    }

    pub(crate) fn store_bytes_offset(
        &mut self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        bytes: SymBytes,
    ) {
        self.store_offset_with(cx, offset.word, offset.minimum, |_| bytes);
    }

    pub(crate) fn load_word(
        &self,
        cx: &mut SymCx,
        offset: usize,
    ) -> Result<SymExpr, SymbolicError> {
        Ok(self.read_bytes(cx, offset, 32).word_at(cx, 0))
    }

    /// Loads the 32 bytes at `offset`, which the path keeps within `minimum_offset` and
    /// `maximum_offset`. The bytes are only right on that path.
    pub(crate) fn load_word_bytes_offset(
        &mut self,
        cx: &mut SymCx,
        offset: SymExpr,
        minimum_offset: usize,
        maximum_offset: Option<usize>,
    ) -> SymBytes {
        let size = if let Some(offset) = offset.as_const() {
            let Ok(offset) = usize::try_from(offset) else {
                let zero = SymExpr::zero(cx);
                return SymBytes::word(cx, zero);
            };
            SymExpr::constant(cx, U256::from(Self::size_after_access(offset, 32)))
        } else {
            Self::size_after_access_word(cx, offset.clone(), 32)
        };
        self.expand_to(cx, size);
        // Share the byte-read path so symbolic writes are included.
        self.read_bytes_offset_with_bounds(cx, offset, 32, minimum_offset, maximum_offset)
    }

    pub(crate) fn read_concrete(
        &self,
        cx: &mut SymCx,
        offset: usize,
        size: usize,
    ) -> Result<Vec<u8>, SymbolicError> {
        if let Some(bytes) = self.read_stored_bytes(cx, offset, size) {
            return bytes.concrete_bytes(cx, "symbolic memory read");
        }

        (0..size)
            .map(|idx| {
                let value = self.byte(cx, offset + idx).as_const();
                value
                    .map(|value| value.to::<u8>())
                    .ok_or(SymbolicError::Unsupported("symbolic memory read"))
            })
            .collect()
    }

    pub(crate) fn read_byte_exprs(
        &self,
        cx: &mut SymCx,
        offset: usize,
        size: usize,
    ) -> Vec<SymExpr> {
        self.read_bytes(cx, offset, size).materialize(cx)
    }

    pub(crate) fn read_byte_exprs_offset(
        &self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        size: usize,
    ) -> Vec<SymExpr> {
        self.read_bytes_offset(cx, offset, size).materialize(cx)
    }

    pub(crate) fn read_bytes(&self, cx: &mut SymCx, offset: usize, size: usize) -> SymBytes {
        let word = SymExpr::constant(cx, U256::from(offset));
        self.read_bytes_offset_with_bounds(cx, word, size, offset, Some(offset))
    }

    pub(crate) fn read_bytes_offset(
        &self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        size: usize,
    ) -> SymBytes {
        let MemoryOffset { word, minimum, maximum } = offset;
        self.read_bytes_offset_with_bounds(cx, word, size, minimum, maximum)
    }

    pub(crate) fn read_bytes_offset_with_bounds(
        &self,
        cx: &mut SymCx,
        offset: SymExpr,
        size: usize,
        minimum_offset: usize,
        maximum_offset: Option<usize>,
    ) -> SymBytes {
        if let Some(offset) = offset.as_const() {
            let Ok(offset) = usize::try_from(offset) else {
                return SymBytes::concrete(cx, vec![0; size]);
            };
            if let Some(bytes) = self.read_stored_bytes(cx, offset, size) {
                return bytes;
            }
            let bytes = (0..size).map(|idx| self.byte(cx, offset + idx)).collect();
            SymBytes::exprs(cx, bytes)
        } else if let Some(maximum_offset) = maximum_offset
            && maximum_offset.checked_add(size).is_some()
            && self.all_writes_bounded()
        {
            // No byte wraps, and all select from the same region, so read that once.
            let end = self.materialized_size.min(maximum_offset.saturating_add(1));
            let region_size = (end + size).saturating_sub(minimum_offset);
            let region = self.read_bytes(cx, minimum_offset, region_size);
            let offsets = offset.possible_values(minimum_offset..end);
            // An element of an array is selected as a whole word, as the integer encoding gives up
            // on a word of 32 selected bytes if these are symbolic.
            let mut starts = offsets.clone();
            if size == 32 && starts.next().zip(starts.next()).is_none_or(|(a, b)| b - a >= 32) {
                let word = offset.select_value(cx, offsets, |cx, offset| {
                    region.word_at(cx, offset - minimum_offset)
                });
                return SymBytes::word(cx, word);
            }
            let region = region.materialize(cx);
            let bytes = (0..size)
                .map(|idx| {
                    offset.select_value(cx, offsets.clone(), |_, offset| {
                        region[offset - minimum_offset + idx].clone()
                    })
                })
                .collect();
            SymBytes::exprs(cx, bytes)
        } else {
            let bytes = (0..size)
                .map(|idx| {
                    self.byte_dynamic_with_delta_and_bounds(
                        cx,
                        &offset,
                        idx,
                        minimum_offset,
                        maximum_offset,
                    )
                })
                .collect();
            SymBytes::exprs(cx, bytes)
        }
    }

    /// Returns whether every write is at a constant offset and ends within `materialized_size`.
    fn all_writes_bounded(&self) -> bool {
        self.symbolic_writes
            .iter()
            .all(|write| write.concrete_end().is_some_and(|end| end <= self.materialized_size))
    }

    pub(crate) fn load_word_offset_with_bounds(
        &self,
        cx: &mut SymCx,
        base: &SymExpr,
        relative_offset: usize,
        minimum_base: usize,
        maximum_base: Option<usize>,
    ) -> SymExpr {
        let offset = SymExpr::add_const(cx, base.clone(), U256::from(relative_offset));
        let maximum_offset = maximum_base.and_then(|offset| offset.checked_add(relative_offset));
        let minimum_offset = if relative_offset == 0 || maximum_offset.is_some() {
            minimum_base.checked_add(relative_offset).unwrap_or_default()
        } else {
            0
        };
        self.read_bytes_offset_with_bounds(cx, offset, 32, minimum_offset, maximum_offset)
            .word_at(cx, 0)
    }

    fn read_stored_bytes(&self, cx: &mut SymCx, offset: usize, size: usize) -> Option<SymBytes> {
        if size == 0 {
            return Some(SymBytes::empty(cx));
        }
        let end = offset.checked_add(size)?;

        let mut unresolved = vec![(offset, end)];
        let mut pieces = Vec::new();

        for write in self.symbolic_writes.iter().rev() {
            if unresolved.is_empty() {
                break;
            }

            let write_offset = write.concrete_offset()?;
            let write_end = write.concrete_end()?;

            if write_end <= offset || end <= write_offset {
                continue;
            }

            let mut next_unresolved = Vec::new();
            for (start, end) in unresolved {
                let overlap_start = start.max(write_offset);
                let overlap_end = end.min(write_end);

                if overlap_start >= overlap_end {
                    next_unresolved.push((start, end));
                    continue;
                }

                if start < overlap_start {
                    next_unresolved.push((start, overlap_start));
                }

                pieces.push((
                    overlap_start - offset,
                    write.bytes.slice_concrete(
                        cx,
                        overlap_start - write_offset,
                        overlap_end - overlap_start,
                    ),
                ));

                if overlap_end < end {
                    next_unresolved.push((overlap_end, end));
                }
            }
            unresolved = next_unresolved;
        }

        pieces.extend(
            unresolved
                .into_iter()
                .map(|(start, end)| (start - offset, SymBytes::concrete(cx, vec![0; end - start]))),
        );
        pieces.sort_by_key(|(offset, _)| *offset);

        Some(SymBytes::concat(cx, pieces.into_iter().map(|(_, bytes)| bytes)))
    }

    pub(crate) fn read_byte_exprs_symbolic_size(
        &self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        size: SymExpr,
        max_size: usize,
    ) -> Vec<SymExpr> {
        self.read_bytes_symbolic_size(cx, offset, size, max_size).materialize(cx)
    }

    pub(crate) fn read_bytes_symbolic_size(
        &self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        size: SymExpr,
        max_size: usize,
    ) -> SymBytes {
        if let Some(size) = size.eval() {
            let size = usize::try_from(size).map_or(max_size, |size| size.min(max_size));
            let bytes = self.read_bytes_offset(cx, offset, size);
            let padding = SymBytes::concrete(cx, vec![0; max_size - size]);
            return SymBytes::concat(cx, [bytes, padding]);
        }

        let bytes = self.read_bytes_offset(cx, offset, max_size);
        SymBytes::sized(cx, bytes, size, max_size)
    }

    pub(crate) fn byte(&self, cx: &mut SymCx, offset: usize) -> SymExpr {
        // The last write that covers `offset` at a constant offset hides every write before it.
        let mut writes = self.symbolic_writes.as_slice();
        let mut result = match writes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(base_idx, write)| Some((base_idx, write.concrete_byte_index(offset)?)))
        {
            Some((base_idx, idx)) => {
                let byte = writes[base_idx].bytes.byte(cx, idx);
                writes = &writes[base_idx + 1..];
                byte
            }
            None => SymExpr::zero(cx),
        };

        // Later writes at constant offsets do not cover `offset`.
        for write in writes {
            if write.concrete_offset().is_some() || write.minimum_offset > offset {
                continue;
            }
            let offset = SymExpr::constant(cx, U256::from(offset));
            // The condition below holds for no index but this one.
            let index = SymExpr::binop(cx, SymBinOp::Sub, offset.clone(), write.offset.clone());
            for idx in index.possible_values(0..write.bytes.len()) {
                let write_offset = SymExpr::add_const(cx, write.offset.clone(), U256::from(idx));
                let condition = SymBoolExpr::eq(cx, write_offset, offset.clone());
                let byte = write.bytes.byte(cx, idx);
                result = SymExpr::ite(cx, condition, byte, result);
            }
        }
        result
    }

    /// Reads the byte at `offset + delta`.
    ///
    /// Symbolic stores need not extend `materialized_size`, even when their offsets
    /// are const-evaluable. Enumerate that region only if it contains every write;
    /// otherwise fold all writes in insertion order so later writes win.
    fn byte_dynamic_with_delta_and_bounds(
        &self,
        cx: &mut SymCx,
        offset: &SymExpr,
        delta: usize,
        minimum_offset: usize,
        maximum_offset: Option<usize>,
    ) -> SymExpr {
        let maximum_target = maximum_offset.and_then(|offset| offset.checked_add(delta));
        let target_non_wrapping = delta == 0 || maximum_target.is_some();

        if target_non_wrapping && self.all_writes_bounded() {
            let offsets = offset.possible_values(0..self.materialized_size.saturating_sub(delta));
            return offset.select_value(cx, offsets, |cx, offset| self.byte(cx, offset + delta));
        }

        let target = SymExpr::add_const(cx, offset.clone(), U256::from(delta));
        let minimum_target = if target_non_wrapping {
            minimum_offset.checked_add(delta).unwrap_or_default()
        } else {
            0
        };
        let gas_dependent_offset = offset.contains_gasleft();
        let mut result = SymExpr::zero(cx);
        for write in &self.symbolic_writes {
            if write.concrete_end().is_some_and(|end| end <= minimum_target)
                || maximum_target.is_some_and(|target| write.minimum_offset > target)
            {
                continue;
            }
            if !gas_dependent_offset
                && !write.offset.contains_gasleft()
                && let Some(index) = target.constant_difference(&write.offset)
            {
                if let Ok(index) = usize::try_from(index)
                    && index < write.bytes.len()
                {
                    result = write.bytes.byte(cx, index);
                }
                continue;
            }
            // The condition below holds for no index but this one.
            let index = SymExpr::binop(cx, SymBinOp::Sub, target.clone(), write.offset.clone());
            for idx in index.possible_values(0..write.bytes.len()) {
                let write_offset = SymExpr::add_const(cx, write.offset.clone(), U256::from(idx));
                let condition = SymBoolExpr::eq(cx, write_offset, target.clone());
                let byte = write.bytes.byte(cx, idx);
                result = SymExpr::ite(cx, condition, byte, result);
            }
        }
        result
    }

    pub(crate) fn size_word(&self, cx: &mut SymCx) -> SymExpr {
        self.logical_size.clone().unwrap_or_else(|| SymExpr::zero(cx))
    }

    /// Returns expressions that together identify the whole contents of this memory: equal
    /// lists mean equal memory.
    pub(crate) fn identity_exprs(&self, cx: &mut SymCx) -> Vec<SymExpr> {
        let mut exprs = self.read_bytes(cx, 0, self.materialized_size).materialize(cx);
        exprs.push(SymExpr::constant(cx, U256::from(self.materialized_size)));
        for write in &self.symbolic_writes {
            exprs.push(write.offset.clone());
            exprs.push(SymExpr::constant(cx, U256::from(write.bytes.len())));
            exprs.extend(write.bytes.materialize(cx));
        }
        exprs
    }

    pub(crate) fn size_after_range_expansion_word(
        &self,
        cx: &mut SymCx,
        offset: SymExpr,
        size: SymExpr,
    ) -> SymExpr {
        let current = self.size_word(cx);
        let expanded = Self::size_after_range_word(cx, offset, size);
        Self::max_size_word(cx, current, expanded)
    }

    pub(crate) fn expand_range(&mut self, cx: &mut SymCx, offset: SymExpr, size: SymExpr) {
        if let (Some(offset), Some(size)) = (offset.as_const(), size.as_const())
            && let (Ok(offset), Ok(size)) = (usize::try_from(offset), usize::try_from(size))
        {
            if size != 0 {
                let size = Self::size_after_access(offset, size);
                let size = SymExpr::constant(cx, U256::from(size));
                self.expand_to(cx, size);
            }
            return;
        }
        let size = Self::size_after_range_word(cx, offset, size);
        self.expand_to(cx, size);
    }

    /// Zero-fills `[dest, dest + size)` in place over a guarded memory range.
    ///
    /// Callers must first guard `(dest, size)` so that whenever `size != 0`, `dest + size` fits
    /// within host memory (`<= usize::MAX & !31`). Unwritten bytes in `SymMemory` already read as
    /// zero, so only existing writes that can overlap `[dest, dest + size)` need their overlapping
    /// bytes masked to zero.
    pub(crate) fn zero_range(
        &mut self,
        cx: &mut SymCx,
        dest: SymExpr,
        size: SymExpr,
        minimum_dest: usize,
        maximum_dest: Option<usize>,
        maximum_size: Option<usize>,
    ) {
        self.expand_range(cx, dest.clone(), size.clone());
        if size.as_const().is_some_and(|size| size.is_zero()) || maximum_size == Some(0) {
            return;
        }

        let host_max = usize::MAX & !31usize;
        let maximum_end =
            maximum_dest.zip(maximum_size).and_then(|(dest, size)| dest.checked_add(size));
        let dest_has_gasleft = dest.contains_gasleft();

        for write in &mut self.symbolic_writes {
            let write_len = write.bytes.len();
            if write_len == 0 {
                continue;
            }
            if write.concrete_end().is_some_and(|end| end <= minimum_dest)
                || maximum_end.is_some_and(|end| write.minimum_offset >= end)
            {
                continue;
            }

            // When `write.offset` and `dest` differ by a constant within host memory, every
            // guarded `size > 0` model orders `write.offset + idx` and `dest` without wrapping.
            if !dest_has_gasleft && !write.offset.contains_gasleft() {
                if let Some(before) = dest.constant_difference(&write.offset)
                    && let Ok(before) = usize::try_from(before)
                    && before <= host_max
                    && before >= write_len
                {
                    continue;
                }
                if let Some(after) = write.offset.constant_difference(&dest)
                    && let Ok(after) = usize::try_from(after)
                    && after <= host_max
                {
                    if maximum_size.is_some_and(|max_size| after >= max_size) {
                        continue;
                    }
                    zero_bytes_in_range(cx, &mut write.bytes, |cx, idx| {
                        let rel = after.checked_add(idx)?;
                        if maximum_size.is_some_and(|max_size| rel >= max_size) {
                            return None;
                        }
                        let rel = SymExpr::constant(cx, U256::from(rel));
                        Some(SymBoolExpr::cmp(cx, SymCmpOp::Ult, rel, size.clone()))
                    });
                    continue;
                }
            }

            zero_bytes_in_range(cx, &mut write.bytes, |cx, idx| {
                let addr = SymExpr::add_const(cx, write.offset.clone(), U256::from(idx));
                let at_or_after_dest =
                    SymBoolExpr::cmp(cx, SymCmpOp::Uge, addr.clone(), dest.clone());
                let rel = SymExpr::binop(cx, SymBinOp::Sub, addr, dest.clone());
                let before_end = SymBoolExpr::cmp(cx, SymCmpOp::Ult, rel, size.clone());
                Some(SymBoolExpr::and(cx, vec![at_or_after_dest, before_end]))
            });
        }
    }

    pub(crate) fn copy_bytes_size_offset(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        size: SymExpr,
        src: SymBytes,
    ) {
        if src.is_empty() {
            return;
        }
        if let Some(size) = size.eval() {
            let size = usize::try_from(size).map_or(src.len(), |size| size.min(src.len()));
            if size != 0 {
                let src = src.slice_concrete(cx, 0, size);
                self.store_bytes_offset(cx, dest, src);
            }
            return;
        }

        if let Some(offset) = dest.word.as_const() {
            if let Ok(offset) = usize::try_from(offset) {
                let bytes = (0..src.len())
                    .map(|idx| {
                        let source = src.byte(cx, idx);
                        let existing = self.byte(cx, offset + idx);
                        Self::copy_size_byte(cx, idx, &size, source, existing)
                    })
                    .collect::<Vec<_>>();
                let bytes = SymBytes::exprs(cx, bytes);
                self.store_symbolic_sized_bytes(cx, dest, bytes, size);
            }
        } else {
            let bytes = (0..src.len())
                .map(|idx| {
                    let existing = self.call_output_existing_byte(cx, &dest, idx);
                    let source = src.byte(cx, idx);
                    Self::copy_size_byte(cx, idx, &size, source, existing)
                })
                .collect();
            let bytes = SymBytes::exprs(cx, bytes);
            self.store_symbolic_sized_bytes(cx, dest, bytes, size);
        }
    }

    pub(crate) fn copy_calldata_to_offset(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        offset: SymExpr,
        size: usize,
        calldata: &SymCalldata,
    ) {
        let bytes = if offset.as_const().is_some_and(|offset| usize::try_from(offset).is_err()) {
            SymBytes::concrete(cx, vec![0; size])
        } else {
            calldata.read_bytes_offset(cx, offset, size)
        };
        self.store_bytes_offset(cx, dest, bytes);
    }

    pub(crate) fn copy_calldata_symbolic_size(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        offset: SymExpr,
        size: SymExpr,
        max_size: usize,
        calldata: &SymCalldata,
    ) {
        let bytes = calldata.read_bytes_offset(cx, offset, max_size);
        self.copy_bytes_size_offset(cx, dest, size, bytes);
    }

    fn copy_size_byte(
        cx: &mut SymCx,
        idx: usize,
        size: &SymExpr,
        source: SymExpr,
        existing: SymExpr,
    ) -> SymExpr {
        let idx = SymExpr::constant(cx, U256::from(idx));
        let condition = SymBoolExpr::cmp(cx, SymCmpOp::Ult, idx, size.clone());
        SymExpr::ite(cx, condition, source, existing)
    }

    pub(crate) fn copy_return_data_to_offset(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        offset: SymExpr,
        size: usize,
        return_data: &SymReturnData,
    ) -> Result<(), SymbolicError> {
        if size == 0 {
            return Ok(());
        }
        return_data.check_copy_range(&offset, size)?;
        let bytes = return_data.read_bytes_offset(cx, offset, size);
        self.store_bytes_offset(cx, dest, bytes);
        Ok(())
    }

    pub(crate) fn copy_return_data_symbolic_size(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        offset: SymExpr,
        size: SymExpr,
        max_size: usize,
        return_data: &SymReturnData,
    ) -> Result<(), SymbolicError> {
        if max_size == 0 {
            return Ok(());
        }
        return_data.check_copy_range(&offset, max_size)?;
        let bytes = return_data.read_bytes_offset(cx, offset, max_size);
        self.copy_bytes_size_offset(cx, dest, size, bytes);
        Ok(())
    }

    pub(crate) fn copy_call_output_offset(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        size: &BoundedCopySize,
        return_data: &SymReturnData,
    ) -> Result<(), SymbolicError> {
        match size {
            BoundedCopySize::Concrete(size) => {
                if *size != 0 {
                    let copy_size = (*size).min(return_data.len());
                    let bytes = if return_data.len_word.as_const().is_none() {
                        let bytes = (0..copy_size)
                            .map(|idx| self.call_output_byte(cx, &dest, idx, None, return_data))
                            .collect::<Vec<_>>();
                        SymBytes::exprs(cx, bytes)
                    } else {
                        let offset = SymExpr::zero(cx);
                        return_data.read_bytes_offset(cx, offset, copy_size)
                    };
                    let size = SymExpr::constant(cx, U256::from(*size));
                    self.store_symbolic_sized_bytes(cx, dest, bytes, size);
                }
            }
            BoundedCopySize::Symbolic { size, max_size } => {
                if *max_size != 0 {
                    let copy_size = (*max_size).min(return_data.len());
                    let bytes = (0..copy_size)
                        .map(|idx| self.call_output_byte(cx, &dest, idx, Some(size), return_data))
                        .collect::<Vec<_>>();
                    let bytes = SymBytes::exprs(cx, bytes);
                    self.store_symbolic_sized_bytes(cx, dest, bytes, size.clone());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn call_output_byte(
        &self,
        cx: &mut SymCx,
        dest: &MemoryOffset,
        idx: usize,
        output_size: Option<&SymExpr>,
        return_data: &SymReturnData,
    ) -> SymExpr {
        let mut guards = Vec::new();
        if let Some(output_size) = output_size {
            let idx_expr = SymExpr::constant(cx, U256::from(idx));
            guards.push(SymBoolExpr::cmp(cx, SymCmpOp::Ult, idx_expr, output_size.clone()));
        }
        if return_data.len_word.as_const().is_none() {
            let idx_expr = SymExpr::constant(cx, U256::from(idx));
            guards.push(SymBoolExpr::cmp(
                cx,
                SymCmpOp::Ult,
                idx_expr,
                return_data.len_word.clone(),
            ));
        }
        let guard = SymBoolExpr::and(cx, guards);
        match guard.as_const() {
            Some(true) => return_data.byte(cx, idx),
            Some(false) => self.call_output_existing_byte(cx, dest, idx),
            None => {
                let byte = return_data.byte(cx, idx);
                let existing = self.call_output_existing_byte(cx, dest, idx);
                SymExpr::ite(cx, guard, byte, existing)
            }
        }
    }

    pub(crate) fn call_output_existing_byte(
        &self,
        cx: &mut SymCx,
        dest: &MemoryOffset,
        idx: usize,
    ) -> SymExpr {
        if let Some(dest) = dest.word.as_const() {
            match usize::try_from(dest) {
                Ok(dest) => self.byte(cx, dest + idx),
                Err(_) => SymExpr::zero(cx),
            }
        } else {
            self.byte_dynamic_with_delta_and_bounds(cx, &dest.word, idx, dest.minimum, dest.maximum)
        }
    }

    pub(crate) fn copy_memory_to_offset(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        src: MemoryOffset,
        size: usize,
    ) {
        if size == 0 {
            return;
        }
        let bytes = self.read_bytes_offset(cx, src, size);
        self.store_bytes_offset(cx, dest, bytes);
    }

    pub(crate) fn copy_memory_symbolic_size(
        &mut self,
        cx: &mut SymCx,
        dest: MemoryOffset,
        src: MemoryOffset,
        size: SymExpr,
        max_size: usize,
    ) {
        if max_size == 0 {
            return;
        }
        let source = self.read_bytes_offset(cx, src, max_size);
        self.copy_bytes_size_offset(cx, dest, size, source);
    }

    pub(crate) fn return_data(
        &self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        size: usize,
    ) -> SymReturnData {
        let bytes = self.read_bytes_offset(cx, offset, size);
        SymReturnData::from_bytes(cx, bytes)
    }

    pub(crate) fn return_data_symbolic_size(
        &self,
        cx: &mut SymCx,
        offset: MemoryOffset,
        size: SymExpr,
        max_size: usize,
    ) -> SymReturnData {
        SymReturnData {
            bytes: self.read_bytes_symbolic_size(cx, offset, size.clone(), max_size),
            len_word: size,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymCode {
    bytes: SymBytes,
    jump_table: JumpTable,
    /// Whether revm stores this code as legacy bytecode, which is never an EIP-7702 delegation.
    legacy: bool,
    /// The first opcode position with a symbolic byte. That byte may be a `JUMPDEST` or a `PUSH`
    /// that hides later ones, so the jump table is unknown from this position on.
    symbolic_jumpdests_from: Option<usize>,
    /// The code size, at most `bytes.len()`, which only initcode has symbolic.
    size_word: SymExpr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GuardedOpcode {
    End,
    Concrete(u8),
    SymbolicSize { condition: SymBoolExpr, opcode: u8 },
}

impl SymCode {
    pub(crate) fn empty(cx: &mut SymCx) -> Self {
        Self {
            bytes: SymBytes::empty(cx),
            jump_table: JumpTable::default(),
            legacy: true,
            symbolic_jumpdests_from: None,
            size_word: SymExpr::zero(cx),
        }
    }

    pub(crate) fn from_byte_exprs(cx: &mut SymCx, bytes: Vec<SymExpr>) -> Self {
        let bytes = SymBytes::exprs(cx, bytes);
        Self::from_bytes(cx, bytes)
    }

    pub(crate) fn from_bytes(cx: &mut SymCx, bytes: SymBytes) -> Self {
        let (analysis, symbolic_jumpdests_from) = if let Some(bytes) = bytes.as_concrete_slice() {
            (bytes.to_vec(), None)
        } else {
            let bytes = (0..bytes.len())
                .map(|idx| bytes.byte(cx, idx).as_const().map(|value| value.to::<u8>()))
                .collect::<Vec<_>>();
            let symbolic_jumpdests_from = first_symbolic_opcode(&bytes);
            (
                bytes.into_iter().map(|byte| byte.unwrap_or(opcode::STOP)).collect(),
                symbolic_jumpdests_from,
            )
        };
        let analyzed = Bytecode::new_legacy(Bytes::from(analysis));
        let jump_table = analyzed.legacy_jump_table().cloned().unwrap_or_default();
        let size_word = SymExpr::constant(cx, U256::from(bytes.len()));
        Self { bytes, jump_table, legacy: false, symbolic_jumpdests_from, size_word }
    }

    /// Initcode of a size of at most `bytes.len()`, whose bytes past its end are zero.
    pub(crate) fn with_size_word(cx: &mut SymCx, bytes: SymBytes, size_word: SymExpr) -> Self {
        Self { size_word, ..Self::from_bytes(cx, bytes) }
    }

    pub(crate) fn concrete(cx: &mut SymCx, bytes: Vec<u8>) -> Self {
        Self::from_bytecode(cx, &Bytecode::new_legacy(Bytes::from(bytes)))
    }

    pub(crate) fn from_bytecode(cx: &mut SymCx, bytecode: &Bytecode) -> Self {
        let bytes = SymBytes::concrete(cx, bytecode.original_byte_slice().to_vec());
        let jump_table = bytecode.legacy_jump_table().cloned().unwrap_or_default();
        let size_word = SymExpr::constant(cx, U256::from(bytes.len()));
        Self {
            bytes,
            jump_table,
            legacy: !bytecode.is_eip7702(),
            symbolic_jumpdests_from: None,
            size_word,
        }
    }

    /// Returns the number of code bytes, which is the bound of a symbolic size.
    pub(crate) fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn size_word(&self) -> SymExpr {
        self.size_word.clone()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Returns the code bytes, which identify the code.
    pub(crate) const fn bytes(&self) -> &SymBytes {
        &self.bytes
    }

    /// Returns whether this is the same code as `other`, if it does not depend on symbolic bytes.
    pub(crate) fn is_same(&self, other: &Self) -> Option<bool> {
        if self.bytes == other.bytes && self.size_word == other.size_word {
            return Some(true);
        }
        Some(self.bytes.as_concrete_slice()? == other.bytes.as_concrete_slice()?)
    }

    /// Returns whether `dest` is a valid jump destination.
    ///
    /// Fails when a symbolic code byte at or before `dest` can change the jump table.
    pub(crate) fn is_valid_jumpdest(&self, dest: usize) -> Result<bool, SymbolicError> {
        if self.symbolic_jumpdests_from.is_some_and(|from| dest >= from) {
            return Err(SymbolicError::Unsupported("symbolic bytecode jump table"));
        }
        Ok(self.jump_table.is_valid(dest))
    }

    /// If `pc` is a concrete `JUMPDEST; PUSH{0..4} target; JUMP` trampoline to a valid `JUMPDEST`
    /// active under `spec_id`, returns `Some(target)`.
    pub(crate) fn trampoline_target(
        &self,
        cx: &mut SymCx,
        spec_id: SpecId,
        pc: usize,
    ) -> Option<usize> {
        if !self.is_valid_jumpdest(pc).ok()? {
            return None;
        }
        let op = self.opcode(cx, pc + 1).ok()??;
        let (target, next_pc) = if op == opcode::PUSH0 {
            if spec_id < SpecId::SHANGHAI {
                return None;
            }
            (0usize, pc + 2)
        } else if (opcode::PUSH1..=opcode::PUSH4).contains(&op) {
            let len = (op - opcode::PUSH1 + 1) as usize;
            let word = self.push_data_word(cx, pc + 2, len).as_const()?;
            (usize::try_from(word).ok()?, pc + 2 + len)
        } else {
            return None;
        };
        let jump = self.opcode(cx, next_pc).ok()??;
        if jump != opcode::JUMP {
            return None;
        }
        self.is_valid_jumpdest(target).ok()?.then_some(target)
    }

    /// Returns whether the code at `pc` runs straight into a revert, following jumps to
    /// destinations pushed on the way. An overflow check that fails, for example, does.
    pub(crate) fn only_reverts(&self, cx: &mut SymCx, mut pc: usize) -> bool {
        /// Maximum number of instructions to follow.
        const MAX_STEPS: usize = 512;

        // The words pushed on the way, known if they are constants.
        let mut stack = Vec::new();
        for _ in 0..MAX_STEPS {
            let Ok(Some(op)) = self.opcode(cx, pc) else { return false };
            pc += 1;
            match op {
                opcode::REVERT | opcode::INVALID => return true,
                opcode::PUSH0..=opcode::PUSH32 => {
                    let len = usize::from(op - opcode::PUSH0);
                    stack.push(self.push_data_word(cx, pc, len).as_const());
                    pc += len;
                }
                opcode::DUP1..=opcode::DUP16 => {
                    let depth = usize::from(op - opcode::DUP1) + 1;
                    stack.push(stack.len().checked_sub(depth).and_then(|at| stack[at]));
                }
                opcode::SWAP1..=opcode::SWAP16 => {
                    let depth = usize::from(op - opcode::SWAP1) + 2;
                    while stack.len() < depth {
                        stack.insert(0, None);
                    }
                    let top = stack.len() - 1;
                    stack.swap(top, top + 1 - depth);
                }
                opcode::JUMP => {
                    let Some(dest) =
                        stack.pop().flatten().and_then(|dest| usize::try_from(dest).ok())
                    else {
                        return false;
                    };
                    if !self.is_valid_jumpdest(dest).is_ok_and(|valid| valid) {
                        return false;
                    }
                    pc = dest;
                }
                opcode::JUMPI | opcode::STOP | opcode::RETURN | opcode::SELFDESTRUCT => {
                    return false;
                }
                _ => {
                    let Some(op) = OpCode::new(op) else { return true };
                    stack.truncate(stack.len().saturating_sub(op.inputs() as usize));
                    stack.resize(stack.len() + op.outputs() as usize, None);
                }
            }
        }
        false
    }

    /// Returns whether this code may do anything else than halt when it gets less gas than it
    /// needs: it reads the gas that is left, or goes on after a call or creation ran out of gas.
    pub(crate) fn observes_gas(&self) -> bool {
        let Some(bytes) = self.bytes.as_concrete_slice() else { return true };
        let mut pc = 0;
        while let Some(&op) = bytes.get(pc) {
            pc += 1;
            match op {
                opcode::GAS
                | opcode::CREATE
                | opcode::CREATE2
                | opcode::CALL
                | opcode::CALLCODE
                | opcode::DELEGATECALL
                | opcode::STATICCALL => return true,
                opcode::PUSH1..=opcode::PUSH32 => pc += usize::from(op - opcode::PUSH0),
                _ => {}
            }
        }
        false
    }

    /// Returns the condition under which this code is an EIP-7702 delegation designator,
    /// `0xef0100 || delegate`, or `None` when it cannot be one.
    pub(crate) fn eip7702_designator_condition(&self, cx: &mut SymCx) -> Option<SymBoolExpr> {
        if self.legacy || self.len() != EIP7702_BYTECODE_LEN {
            return None;
        }
        let prefix = SymBytes::concrete(cx, [EIP7702_MAGIC_BYTES, &[EIP7702_VERSION]].concat());
        self.read_bytes(cx, 0, prefix.len()).prefix_condition(cx, &prefix)
    }

    /// Returns the delegate of an EIP-7702 delegation designator, `0xef0100 || delegate`, as its
    /// 20 bytes, which may be symbolic.
    pub(crate) fn eip7702_delegate(
        &self,
        cx: &mut SymCx,
    ) -> Result<Option<SymBytes>, SymbolicError> {
        let Some(delegated) = self.eip7702_designator_condition(cx) else {
            return Ok(None);
        };
        if delegated.as_const() != Some(true) {
            return Err(SymbolicError::Unsupported("symbolic EIP-7702 delegation"));
        }
        Ok(Some(self.read_bytes(cx, EIP7702_MAGIC_BYTES.len() + 1, 20)))
    }

    pub(crate) fn opcode(&self, cx: &mut SymCx, pc: usize) -> Result<Option<u8>, SymbolicError> {
        if pc >= self.len() {
            return Ok(None);
        }
        let value = self.bytes.byte(cx, pc).as_const();
        Ok(Some(value.ok_or(SymbolicError::Unsupported("symbolic bytecode opcode"))?.to::<u8>()))
    }

    pub(crate) fn guarded_opcode(
        &self,
        cx: &mut SymCx,
        pc: usize,
    ) -> Result<GuardedOpcode, SymbolicError> {
        if pc >= self.len() {
            return Ok(GuardedOpcode::End);
        }
        let byte = self.bytes.byte(cx, pc);
        if let Some(value) = byte.as_const() {
            return Ok(GuardedOpcode::Concrete(value.to::<u8>()));
        }
        // A code byte under a symbolic size reads as `ite(index < size, opcode, 0)`.
        if let SymExprKind::Ite(condition, then_expr, else_expr) = byte.kind()
            && else_expr.as_const().is_some_and(|value| value.is_zero())
            && let Some(value) = then_expr.as_const()
        {
            return Ok(if value.is_zero() {
                GuardedOpcode::Concrete(0)
            } else {
                GuardedOpcode::SymbolicSize {
                    condition: condition.clone(),
                    opcode: value.to::<u8>(),
                }
            });
        }
        Err(SymbolicError::Unsupported("symbolic bytecode opcode"))
    }

    pub(crate) fn read_byte_exprs(
        &self,
        cx: &mut SymCx,
        offset: usize,
        size: usize,
    ) -> Vec<SymExpr> {
        self.read_bytes(cx, offset, size).materialize(cx)
    }

    pub(crate) fn read_byte_exprs_offset(
        &self,
        cx: &mut SymCx,
        offset: SymExpr,
        size: usize,
    ) -> Vec<SymExpr> {
        self.read_bytes_offset(cx, offset, size).materialize(cx)
    }

    pub(crate) fn read_bytes(&self, cx: &mut SymCx, offset: usize, size: usize) -> SymBytes {
        self.bytes.slice_concrete(cx, offset, size)
    }

    pub(crate) fn read_bytes_offset(
        &self,
        cx: &mut SymCx,
        offset: SymExpr,
        size: usize,
    ) -> SymBytes {
        self.bytes.read_offset(cx, offset, size)
    }

    pub(crate) fn push_data_word(&self, cx: &mut SymCx, offset: usize, len: usize) -> SymExpr {
        self.bytes.right_aligned_word(cx, offset, len)
    }

    pub(crate) fn concrete_bytes(
        &self,
        cx: &mut SymCx,
        reason: &'static str,
    ) -> Result<Vec<u8>, SymbolicError> {
        self.bytes.concrete_bytes(cx, reason)
    }
}

/// Returns the first opcode position that holds a symbolic byte, skipping concrete push data.
fn first_symbolic_opcode(bytes: &[Option<u8>]) -> Option<usize> {
    let mut pc = 0;
    while let Some(byte) = bytes.get(pc) {
        let Some(op) = *byte else { return Some(pc) };
        pc += 1;
        if (opcode::PUSH1..=opcode::PUSH32).contains(&op) {
            pc += usize::from(op - opcode::PUSH1) + 1;
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymReturnData {
    pub(crate) len_word: SymExpr,
    pub(crate) bytes: SymBytes,
}

impl SymReturnData {
    pub(crate) fn empty(cx: &mut SymCx) -> Self {
        Self { len_word: SymExpr::zero(cx), bytes: SymBytes::empty(cx) }
    }

    pub(crate) fn from_words(cx: &mut SymCx, words: Vec<SymExpr>) -> Self {
        let bytes = words.into_iter().map(|word| word.into_bytes(cx)).collect::<Vec<_>>();
        let bytes = SymBytes::concat(cx, bytes);
        Self::from_bytes(cx, bytes)
    }

    pub(crate) fn from_concrete_bytes(cx: &mut SymCx, bytes: Vec<u8>) -> Self {
        let bytes = SymBytes::concrete(cx, bytes);
        Self::from_bytes(cx, bytes)
    }

    pub(crate) fn from_byte_exprs(cx: &mut SymCx, bytes: Vec<SymExpr>) -> Self {
        let bytes = SymBytes::exprs(cx, bytes);
        Self::from_bytes(cx, bytes)
    }

    pub(crate) fn from_bytes(cx: &mut SymCx, bytes: SymBytes) -> Self {
        let len = bytes.len();
        Self { len_word: SymExpr::constant(cx, U256::from(len)), bytes }
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Fails for a constant `offset` whose `size` bytes run past the end of the return data.
    fn check_copy_range(&self, offset: &SymExpr, size: usize) -> Result<(), SymbolicError> {
        if let Some(offset) = offset.as_const()
            && usize::try_from(offset)
                .ok()
                .is_none_or(|offset| offset.saturating_add(size) > self.len())
        {
            return Err(SymbolicError::Unsupported("out-of-bounds symbolic RETURNDATACOPY"));
        }
        Ok(())
    }

    pub(crate) fn byte(&self, cx: &mut SymCx, offset: usize) -> SymExpr {
        self.bytes.byte(cx, offset)
    }

    pub(crate) fn read_bytes_offset(
        &self,
        cx: &mut SymCx,
        offset: SymExpr,
        size: usize,
    ) -> SymBytes {
        self.bytes.read_offset(cx, offset, size)
    }

    pub(crate) fn read_concrete(
        &self,
        cx: &mut SymCx,
        reason: &'static str,
    ) -> Result<Vec<u8>, SymbolicError> {
        self.bytes.concrete_bytes(cx, reason)
    }

    pub(crate) fn to_code(&self, cx: &mut SymCx) -> Result<SymCode, SymbolicError> {
        if self.len_word.as_const().is_none() {
            return Err(SymbolicError::Unsupported(
                "CREATE with symbolic runtime size not modeled",
            ));
        }
        // Like revm, CREATE stores runtime code as legacy bytecode.
        Ok(SymCode { legacy: true, ..SymCode::from_bytes(cx, self.bytes.clone()) })
    }
}

/// Zeroes each nonzero byte of `bytes` under the condition `in_range` returns for its index,
/// keeping a byte that `in_range` leaves out.
fn zero_bytes_in_range(
    cx: &mut SymCx,
    bytes: &mut SymBytes,
    mut in_range: impl FnMut(&mut SymCx, usize) -> Option<SymBoolExpr>,
) {
    let zero = SymExpr::zero(cx);
    let mut changed = false;
    let updated = (0..bytes.len())
        .map(|idx| {
            let existing = bytes.byte(cx, idx);
            if existing.as_const().is_some_and(|value| value.is_zero()) {
                return existing;
            }
            let Some(in_range) = in_range(cx, idx) else { return existing };
            let updated = SymExpr::ite(cx, in_range, zero.clone(), existing.clone());
            changed |= updated != existing;
            updated
        })
        .collect::<Vec<_>>();
    if changed {
        *bytes = SymBytes::exprs(cx, updated);
    }
}
