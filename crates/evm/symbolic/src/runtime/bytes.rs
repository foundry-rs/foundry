use super::{expr::hashcons::HashConsed, *};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct SymBytes {
    pub(in crate::runtime) kind: HashConsed<SymBytesKind>,
}

impl fmt::Debug for SymBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind().fmt(f)
    }
}

/// Element ABI normalization applied to each 256-bit word read from a `WordArray`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SymWordElementKind {
    /// Full 256-bit word (`uint256`, `int256`, `bytes32`).
    Raw,
    /// Unsigned integer with `bits < 256` (including `bool` = 1, `address` = 160).
    Uint(usize),
    /// Signed integer with `bits < 256` (sign-extended from `(bits / 8) - 1`).
    Int(usize),
    /// Left-aligned fixed bytes `bytesN` with `1 <= size < 32`.
    FixedBytes(usize),
}

impl SymWordElementKind {
    pub(crate) fn normalize(self, cx: &mut SymCx, raw: SymExpr) -> SymExpr {
        match self {
            Self::Raw => raw,
            Self::Uint(bits) => {
                let mask = SymExpr::constant(cx, mask_bits(U256::MAX, bits));
                SymExpr::binop(cx, SymBinOp::And, raw, mask)
            }
            Self::Int(bits) => signextend_word(cx, U256::from(bits / 8 - 1), raw),
            Self::FixedBytes(size) => {
                let mask = SymExpr::constant(cx, U256::MAX << ((32 - size) * 8));
                SymExpr::binop(cx, SymBinOp::And, raw, mask)
            }
        }
    }

    pub(crate) fn normalize_u256(self, raw: U256) -> U256 {
        match self {
            Self::Raw => raw,
            Self::Uint(bits) => mask_bits(raw, bits),
            Self::Int(bits) => {
                let mask = mask_bits(U256::MAX, bits);
                let sign_bit = U256::ONE << (bits - 1);
                if (raw & sign_bit).is_zero() { raw & mask } else { raw | !mask }
            }
            Self::FixedBytes(size) => raw & (U256::MAX << ((32 - size) * 8)),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) enum SymBytesKind {
    Concrete(Vec<u8>),
    Exprs(Vec<SymExpr>),
    Word(SymExpr),
    Concat(Vec<SymBytes>),
    Slice {
        bytes: SymBytes,
        offset: SymExpr,
        len: usize,
    },
    Sized {
        bytes: SymBytes,
        size: SymExpr,
        max_size: usize,
    },
    /// Unbounded symbolic-length byte buffer backed by an SMT byte array, reading zero past `len`.
    /// `padded_len` is the logical byte span (either `len` or `round32(len)` when ABI-padded).
    ByteArray {
        array: Symbol,
        len: SymExpr,
        padded_len: SymExpr,
    },
    /// Unbounded symbolic-length 32-byte word array backed by an SMT word array.
    WordArray {
        array: Symbol,
        elem_len: SymExpr,
        elem_kind: SymWordElementKind,
    },
    /// Slice of `bytes` starting at `offset` with symbolic length `len`, reading zero past `len`.
    SymbolicSlice {
        bytes: SymBytes,
        offset: SymExpr,
        len: SymExpr,
    },
    /// Concatenation of parts where at least one part has a symbolic length.
    SymbolicConcat(Vec<SymBytes>),
    /// Lazy zero-fill over `[offset, offset + len)` of a symbolic-length buffer.
    Zeroed {
        bytes: SymBytes,
        offset: SymExpr,
        len: SymExpr,
    },
    /// Lazy symbolic-length snapshot of memory writes starting at `offset`.
    MemorySlice {
        writes: Arc<[SymbolicMemoryWrite]>,
        offset: SymExpr,
        len: SymExpr,
    },
}

impl SymBytes {
    fn from_kind(cx: &mut SymCx, kind: SymBytesKind) -> Self {
        cx.mk_bytes_kind(kind)
    }

    /// Returns the bytes a sized buffer was cut from, whose bytes past the size are not zeroed.
    pub(crate) fn without_size(&self) -> Self {
        match self.kind() {
            SymBytesKind::Sized { bytes, .. } => bytes.without_size(),
            _ => self.clone(),
        }
    }

    pub(crate) fn kind(&self) -> &SymBytesKind {
        self.kind.value()
    }

    pub(crate) fn empty(cx: &mut SymCx) -> Self {
        Self::concrete(cx, Vec::new())
    }

    pub(crate) fn concrete(cx: &mut SymCx, bytes: Vec<u8>) -> Self {
        Self::from_kind(cx, SymBytesKind::Concrete(bytes))
    }

    pub(crate) fn as_concrete_slice(&self) -> Option<&[u8]> {
        match self.kind() {
            SymBytesKind::Concrete(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub(crate) fn exprs(cx: &mut SymCx, bytes: Vec<SymExpr>) -> Self {
        if let Ok(concrete) = concrete_expr_bytes(&bytes, "symbolic bytes") {
            Self::concrete(cx, concrete)
        } else {
            Self::from_kind(cx, SymBytesKind::Exprs(bytes))
        }
    }

    pub(crate) fn word(cx: &mut SymCx, word: SymExpr) -> Self {
        if let Some(word) = word.as_const() {
            Self::concrete(cx, word.to_be_bytes::<32>().to_vec())
        } else {
            Self::from_kind(cx, SymBytesKind::Word(word))
        }
    }

    pub(crate) fn concat(cx: &mut SymCx, bytes: impl IntoIterator<Item = Self>) -> Self {
        let mut out = Vec::new();
        let mut symbolic = false;
        for bytes in bytes {
            match bytes.kind() {
                SymBytesKind::Concrete(values) if values.is_empty() => {}
                SymBytesKind::Concat(values) | SymBytesKind::SymbolicConcat(values) => {
                    for value in values {
                        symbolic |= value.has_symbolic_len();
                        out.push(value.clone());
                    }
                }
                _ => {
                    symbolic |= bytes.has_symbolic_len();
                    out.push(bytes);
                }
            }
        }
        match out.len() {
            0 => Self::empty(cx),
            1 => out.pop().expect("single item exists"),
            _ if symbolic => Self::from_kind(cx, SymBytesKind::SymbolicConcat(out)),
            _ => Self::from_kind(cx, SymBytesKind::Concat(out)),
        }
    }

    /// Creates a symbolic-length byte buffer backed by an SMT byte array.
    pub(crate) fn byte_array(
        cx: &mut SymCx,
        array: Symbol,
        len: SymExpr,
        padded_len: SymExpr,
    ) -> Self {
        Self::from_kind(cx, SymBytesKind::ByteArray { array, len, padded_len })
    }

    /// Creates a symbolic-length 32-byte word array backed by an SMT word array.
    pub(crate) fn word_array(
        cx: &mut SymCx,
        array: Symbol,
        elem_len: SymExpr,
        elem_kind: SymWordElementKind,
    ) -> Self {
        Self::from_kind(cx, SymBytesKind::WordArray { array, elem_len, elem_kind })
    }

    /// Creates a symbolic-length slice of `bytes` starting at `offset` with byte length `len`.
    pub(crate) fn symbolic_slice(
        cx: &mut SymCx,
        bytes: Self,
        offset: SymExpr,
        len: SymExpr,
    ) -> Self {
        if len.as_const().is_some_and(|len| len.is_zero()) {
            return Self::empty(cx);
        }
        // Fast path: slicing directly out of an ABI `SymbolicConcat` at a part boundary
        // unwraps straight to the underlying `ByteArray` or `WordArray` with zero wrapper nesting.
        if let SymBytesKind::SymbolicConcat(parts) = bytes.kind() {
            let mut start = SymExpr::zero(cx);
            for part in parts {
                if offset == start || offset.constant_difference(&start) == Some(U256::ZERO) {
                    match part.kind() {
                        SymBytesKind::ByteArray { array, len: arr_len, .. } if *arr_len == len => {
                            return Self::byte_array(cx, *array, len.clone(), len);
                        }
                        SymBytesKind::WordArray { elem_len, .. }
                            if expr_is_elem_len_times_32(&len, elem_len) =>
                        {
                            return part.clone();
                        }
                        _ => {}
                    }
                }
                let part_len = part.len_expr(cx);
                start = SymExpr::binop(cx, SymBinOp::Add, start, part_len);
            }
        }
        if offset.as_const().is_some_and(|offset| offset.is_zero()) {
            match bytes.kind() {
                SymBytesKind::ByteArray { array, len: arr_len, .. } if *arr_len == len => {
                    return Self::byte_array(cx, *array, len.clone(), len);
                }
                SymBytesKind::WordArray { elem_len, .. }
                    if expr_is_elem_len_times_32(&len, elem_len) =>
                {
                    return bytes;
                }
                SymBytesKind::MemorySlice { len: mem_len, .. } if *mem_len == len => {
                    return bytes;
                }
                _ => {}
            }
        }
        if let SymBytesKind::MemorySlice { writes, offset: base_offset, len: mem_len } =
            bytes.kind()
        {
            let guarded_lens = collect_guarded_write_lens(cx, writes, Some(&len));
            if is_guarded_nonneg_small(&offset, &guarded_lens, 6)
                && is_guarded_nonneg_small(&len, &guarded_lens, 6)
            {
                let slice_end = SymExpr::binop(cx, SymBinOp::Add, offset.clone(), len.clone());
                if guarded_expr_ge(mem_len, &slice_end, &guarded_lens) {
                    let target =
                        SymExpr::binop(cx, SymBinOp::Add, base_offset.clone(), offset.clone());
                    if let Some(exact) = find_exact_memory_slice_write(cx, writes, &target, &len) {
                        return exact;
                    }
                }
            }
        }
        Self::from_kind(cx, SymBytesKind::SymbolicSlice { bytes, offset, len })
    }

    /// Lazily zeroes `[offset, offset + len)` inside a symbolic-length buffer.
    pub(crate) fn zero_range_symbolic(
        cx: &mut SymCx,
        bytes: Self,
        offset: SymExpr,
        len: SymExpr,
    ) -> Self {
        if len.as_const().is_some_and(|len| len.is_zero()) {
            return bytes;
        }
        Self::from_kind(cx, SymBytesKind::Zeroed { bytes, offset, len })
    }

    /// Captures a lazy symbolic-length slice of `writes` starting at `offset`.
    pub(crate) fn memory_slice(
        cx: &mut SymCx,
        writes: Arc<[SymbolicMemoryWrite]>,
        offset: SymExpr,
        len: SymExpr,
    ) -> Self {
        if len.as_const().is_some_and(|len| len.is_zero()) {
            return Self::empty(cx);
        }
        Self::from_kind(cx, SymBytesKind::MemorySlice { writes, offset, len })
    }

    pub(crate) fn slice(cx: &mut SymCx, bytes: Self, offset: SymExpr, len: usize) -> Self {
        if len == 0 {
            return Self::empty(cx);
        }
        if let Some(offset) = offset.eval() {
            let Ok(offset) = usize::try_from(offset) else {
                return Self::concrete(cx, vec![0; len]);
            };
            return bytes.slice_concrete(cx, offset, len);
        }
        Self::slice_node(cx, bytes, offset, len)
    }

    fn slice_node(cx: &mut SymCx, bytes: Self, offset: SymExpr, len: usize) -> Self {
        Self::from_kind(cx, SymBytesKind::Slice { bytes, offset, len })
    }

    pub(crate) fn sized(cx: &mut SymCx, bytes: Self, size: SymExpr, max_size: usize) -> Self {
        if max_size == 0 {
            return Self::empty(cx);
        }
        if let Some(size) = size.eval() {
            let size = usize::try_from(size).map_or(max_size, |size| size.min(max_size));
            let bytes = bytes.slice_concrete(cx, 0, size);
            let padding = Self::concrete(cx, vec![0; max_size - size]);
            return Self::concat(cx, [bytes, padding]);
        }
        Self::from_kind(cx, SymBytesKind::Sized { bytes, size, max_size })
    }

    pub(crate) fn concrete_len(&self) -> Option<usize> {
        match self.kind() {
            SymBytesKind::Concrete(bytes) => Some(bytes.len()),
            SymBytesKind::Exprs(bytes) => Some(bytes.len()),
            SymBytesKind::Word(_) => Some(32),
            SymBytesKind::Concat(values) => values
                .iter()
                .try_fold(0usize, |len, bytes| Some(len.saturating_add(bytes.concrete_len()?))),
            SymBytesKind::Slice { len, .. } => Some(*len),
            SymBytesKind::Sized { max_size, .. } => Some(*max_size),
            SymBytesKind::ByteArray { .. }
            | SymBytesKind::WordArray { .. }
            | SymBytesKind::SymbolicSlice { .. }
            | SymBytesKind::SymbolicConcat(_)
            | SymBytesKind::Zeroed { .. }
            | SymBytesKind::MemorySlice { .. } => None,
        }
    }

    pub(crate) fn has_symbolic_len(&self) -> bool {
        self.concrete_len().is_none()
    }

    pub(crate) fn is_all_zero(&self) -> bool {
        match self.kind() {
            SymBytesKind::Concrete(bytes) => bytes.iter().all(|&b| b == 0),
            SymBytesKind::Word(word) => word.as_const().is_some_and(|v| v.is_zero()),
            _ => false,
        }
    }

    /// Returns the byte length of this buffer as a symbolic 256-bit word.
    pub(crate) fn len_expr(&self, cx: &mut SymCx) -> SymExpr {
        if let Some(len) = self.concrete_len() {
            return SymExpr::constant(cx, U256::from(len));
        }
        match self.kind() {
            SymBytesKind::ByteArray { padded_len, .. } => padded_len.clone(),
            SymBytesKind::WordArray { elem_len, .. } => {
                let shift = SymExpr::constant(cx, U256::from(5));
                SymExpr::binop(cx, SymBinOp::Shl, elem_len.clone(), shift)
            }
            SymBytesKind::SymbolicSlice { len, .. } | SymBytesKind::MemorySlice { len, .. } => {
                len.clone()
            }
            SymBytesKind::Zeroed { bytes, .. } => bytes.len_expr(cx),
            SymBytesKind::SymbolicConcat(parts) => {
                let mut total = SymExpr::zero(cx);
                for part in parts {
                    let part_len = part.len_expr(cx);
                    total = SymExpr::binop(cx, SymBinOp::Add, total, part_len);
                }
                total
            }
            SymBytesKind::Concrete(_)
            | SymBytesKind::Exprs(_)
            | SymBytesKind::Word(_)
            | SymBytesKind::Concat(_)
            | SymBytesKind::Slice { .. }
            | SymBytesKind::Sized { .. } => unreachable!("concrete length handled above"),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.concrete_len().unwrap_or(0)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.concrete_len() == Some(0)
    }

    pub(crate) fn byte(&self, cx: &mut SymCx, offset: usize) -> SymExpr {
        match self.kind() {
            SymBytesKind::Concrete(bytes) => bytes
                .get(offset)
                .copied()
                .map(|byte| SymExpr::constant(cx, U256::from(byte)))
                .unwrap_or_else(|| SymExpr::zero(cx)),
            SymBytesKind::Exprs(bytes) => {
                bytes.get(offset).cloned().unwrap_or_else(|| SymExpr::zero(cx))
            }
            SymBytesKind::Word(word) => {
                if offset >= 32 {
                    SymExpr::zero(cx)
                } else if let Some(byte) = word.known_byte(offset) {
                    SymExpr::constant(cx, U256::from(byte))
                } else {
                    word.extracted_byte(cx, offset)
                }
            }
            SymBytesKind::Concat(values) => {
                let mut offset = offset;
                for bytes in values {
                    if offset < bytes.len() {
                        return bytes.byte(cx, offset);
                    }
                    offset = offset.saturating_sub(bytes.len());
                }
                SymExpr::zero(cx)
            }
            SymBytesKind::Slice { bytes, offset: base_offset, len } => {
                if offset >= *len {
                    SymExpr::zero(cx)
                } else if let Some(base_offset) = base_offset.eval() {
                    match usize::try_from(base_offset)
                        .ok()
                        .and_then(|base| base.checked_add(offset))
                    {
                        Some(offset) => bytes.byte(cx, offset),
                        None => SymExpr::zero(cx),
                    }
                } else {
                    bytes.byte_dynamic_with_delta(cx, base_offset, offset)
                }
            }
            SymBytesKind::Sized { bytes, size, max_size } => {
                if offset >= *max_size {
                    return SymExpr::zero(cx);
                }
                let source = bytes.byte(cx, offset);
                let offset = SymExpr::constant(cx, U256::from(offset));
                let condition = SymBoolExpr::cmp(cx, SymCmpOp::Ult, offset, size.clone());
                let zero = SymExpr::zero(cx);
                SymExpr::ite(cx, condition, source, zero)
            }
            SymBytesKind::ByteArray { .. }
            | SymBytesKind::WordArray { .. }
            | SymBytesKind::SymbolicSlice { .. }
            | SymBytesKind::SymbolicConcat(_)
            | SymBytesKind::Zeroed { .. }
            | SymBytesKind::MemorySlice { .. } => {
                let offset = SymExpr::constant(cx, U256::from(offset));
                self.byte_at_expr(cx, &offset)
            }
        }
    }

    /// Reads one byte at symbolic `offset`, returning zero past the end of the buffer.
    pub(crate) fn byte_at_expr(&self, cx: &mut SymCx, offset: &SymExpr) -> SymExpr {
        if cx.poll_timed_out() {
            return SymExpr::zero(cx);
        }
        if let Some(const_offset) = offset.as_const()
            && !self.has_symbolic_len()
        {
            return match usize::try_from(const_offset) {
                Ok(offset) => self.byte(cx, offset),
                Err(_) => SymExpr::zero(cx),
            };
        }
        let cacheable = matches!(
            self.kind(),
            SymBytesKind::SymbolicSlice { .. }
                | SymBytesKind::SymbolicConcat(_)
                | SymBytesKind::Zeroed { .. }
                | SymBytesKind::MemorySlice { .. }
        );
        if cacheable && let Some(cached) = cx.cached_byte_at_expr(self, offset) {
            return cached;
        }
        let result = match self.kind() {
            SymBytesKind::ByteArray { array, len, .. } => {
                let in_bounds = SymBoolExpr::cmp(cx, SymCmpOp::Ult, offset.clone(), len.clone());
                match in_bounds.as_const() {
                    Some(true) => SymExpr::array_select_byte(cx, *array, offset.clone()),
                    Some(false) => SymExpr::zero(cx),
                    None => {
                        let byte = SymExpr::array_select_byte(cx, *array, offset.clone());
                        let zero = SymExpr::zero(cx);
                        SymExpr::ite(cx, in_bounds, byte, zero)
                    }
                }
            }
            SymBytesKind::WordArray { array, elem_len, elem_kind } => {
                let shift = SymExpr::constant(cx, U256::from(5));
                let word_idx = SymExpr::binop(cx, SymBinOp::Shr, offset.clone(), shift);
                let word = word_array_elem(cx, *array, elem_len, *elem_kind, &word_idx);
                let mask = SymExpr::constant(cx, U256::from(31));
                let byte_pos = SymExpr::binop(cx, SymBinOp::And, offset.clone(), mask);
                if let Some(pos) = byte_pos.as_const().and_then(|pos| usize::try_from(pos).ok()) {
                    return word.extracted_byte(cx, pos);
                }
                let thirty_one = SymExpr::constant(cx, U256::from(31));
                let rem = SymExpr::binop(cx, SymBinOp::Sub, thirty_one, byte_pos);
                let three = SymExpr::constant(cx, U256::from(3));
                let bit_shift = SymExpr::binop(cx, SymBinOp::Shl, rem, three);
                let shifted = SymExpr::binop(cx, SymBinOp::Shr, word, bit_shift);
                shifted.low_byte(cx)
            }
            SymBytesKind::SymbolicSlice { bytes, offset: base_offset, len } => {
                let in_bounds = SymBoolExpr::cmp(cx, SymCmpOp::Ult, offset.clone(), len.clone());
                if in_bounds.as_const() == Some(false) {
                    return SymExpr::zero(cx);
                }
                let byte = bytes.byte_in_slice(cx, base_offset, offset);
                let zero = SymExpr::zero(cx);
                SymExpr::ite(cx, in_bounds, byte, zero)
            }
            SymBytesKind::SymbolicConcat(parts) => {
                let mut starts = Vec::with_capacity(parts.len());
                let mut lens = Vec::with_capacity(parts.len());
                let mut cursor = SymExpr::zero(cx);
                for part in parts {
                    starts.push(cursor.clone());
                    let part_len = part.len_expr(cx);
                    cursor = SymExpr::binop(cx, SymBinOp::Add, cursor, part_len.clone());
                    lens.push(part_len);
                }
                let mut result = SymExpr::zero(cx);
                for idx in (0..parts.len()).rev() {
                    let rel =
                        SymExpr::binop(cx, SymBinOp::Sub, offset.clone(), starts[idx].clone());
                    let at_or_after =
                        SymBoolExpr::cmp(cx, SymCmpOp::Uge, offset.clone(), starts[idx].clone());
                    let before_end =
                        SymBoolExpr::cmp(cx, SymCmpOp::Ult, rel.clone(), lens[idx].clone());
                    let in_part = SymBoolExpr::and(cx, vec![at_or_after, before_end]);
                    match in_part.as_const() {
                        Some(false) => {}
                        Some(true) => return parts[idx].byte_at_expr(cx, &rel),
                        None => {
                            let byte = parts[idx].byte_at_expr(cx, &rel);
                            result = SymExpr::ite(cx, in_part, byte, result);
                        }
                    }
                }
                result
            }
            SymBytesKind::Zeroed { bytes, offset: zero_start, len: zero_len } => {
                let rel = SymExpr::binop(cx, SymBinOp::Sub, offset.clone(), zero_start.clone());
                let at_or_after =
                    SymBoolExpr::cmp(cx, SymCmpOp::Uge, offset.clone(), zero_start.clone());
                let before_end = SymBoolExpr::cmp(cx, SymCmpOp::Ult, rel, zero_len.clone());
                let in_zero = SymBoolExpr::and(cx, vec![at_or_after, before_end]);
                match in_zero.as_const() {
                    Some(true) => SymExpr::zero(cx),
                    Some(false) => bytes.byte_at_expr(cx, offset),
                    None => {
                        let byte = bytes.byte_at_expr(cx, offset);
                        let zero = SymExpr::zero(cx);
                        SymExpr::ite(cx, in_zero, zero, byte)
                    }
                }
            }
            SymBytesKind::MemorySlice { writes, offset: base_offset, len } => {
                let in_bounds = SymBoolExpr::cmp(cx, SymCmpOp::Ult, offset.clone(), len.clone());
                if in_bounds.as_const() == Some(false) {
                    return SymExpr::zero(cx);
                }
                // The memory guard bounds `base_offset + len` before the slice is taken, so the sum
                // cannot wrap for an in-bounds `offset`.
                let target = SymExpr::binop(cx, SymBinOp::Add, base_offset.clone(), offset.clone());
                let byte = fold_memory_writes_byte(cx, writes, &target, 0, None);
                match in_bounds.as_const() {
                    Some(true) => byte,
                    _ => {
                        let zero = SymExpr::zero(cx);
                        SymExpr::ite(cx, in_bounds, byte, zero)
                    }
                }
            }
            SymBytesKind::Concrete(_)
            | SymBytesKind::Exprs(_)
            | SymBytesKind::Word(_)
            | SymBytesKind::Concat(_)
            | SymBytesKind::Slice { .. }
            | SymBytesKind::Sized { .. } => self.byte_dynamic_with_delta(cx, offset, 0),
        };
        if cacheable {
            cx.cache_byte_at_expr(self.clone(), offset.clone(), result.clone());
        }
        result
    }

    /// Reads a 32-byte word at symbolic `offset`, using aligned word-level reads when possible.
    pub(crate) fn word_at_expr(&self, cx: &mut SymCx, offset: &SymExpr) -> SymExpr {
        if let Some(word) = self.try_aligned_word_at_expr(cx, offset) {
            return word;
        }
        self.unaligned_word_at_expr(cx, offset)
    }

    /// Reads a 32-byte word at symbolic `offset` one byte at a time.
    fn unaligned_word_at_expr(&self, cx: &mut SymCx, offset: &SymExpr) -> SymExpr {
        let bytes =
            (0..32).map(|idx| self.byte_dynamic_with_delta(cx, offset, idx)).collect::<Vec<_>>();
        SymExpr::from_bytes(cx, bytes)
    }

    /// Fast word-level read when `offset` aligns with a `Word` or `WordArray` part.
    pub(crate) fn try_aligned_word_at_expr(
        &self,
        cx: &mut SymCx,
        offset: &SymExpr,
    ) -> Option<SymExpr> {
        if let Some(const_offset) = offset.as_const()
            && !self.has_symbolic_len()
        {
            return Some(match usize::try_from(const_offset) {
                Ok(offset) => self.word_at(cx, offset),
                Err(_) => SymExpr::zero(cx),
            });
        }
        match self.kind() {
            SymBytesKind::Word(word) if offset.as_const() == Some(U256::ZERO) => Some(word.clone()),
            SymBytesKind::WordArray { array, elem_len, elem_kind }
                if expr_is_multiple_of_32(offset) =>
            {
                let shift = SymExpr::constant(cx, U256::from(5));
                let word_idx = SymExpr::binop(cx, SymBinOp::Shr, offset.clone(), shift);
                Some(word_array_elem(cx, *array, elem_len, *elem_kind, &word_idx))
            }
            SymBytesKind::SymbolicSlice { bytes, offset: base_offset, len }
                if expr_is_multiple_of_32(base_offset)
                    && expr_is_multiple_of_32(offset)
                    && expr_is_multiple_of_32(len) =>
            {
                let in_bounds = SymBoolExpr::cmp(cx, SymCmpOp::Ult, offset.clone(), len.clone());
                if in_bounds.as_const() == Some(false) {
                    return Some(SymExpr::zero(cx));
                }
                let (src_offset, in_range) = bytes.slice_source(cx, base_offset, offset);
                if in_range.as_const() == Some(false) {
                    return Some(SymExpr::zero(cx));
                }
                // Both offsets are multiples of 32, so the whole word lies on one side of `2^256`.
                let word = bytes.try_aligned_word_at_expr(cx, &src_offset)?;
                let readable = SymBoolExpr::and(cx, vec![in_bounds, in_range]);
                let zero = SymExpr::zero(cx);
                Some(SymExpr::ite(cx, readable, word, zero))
            }
            SymBytesKind::MemorySlice { writes, offset: base_offset, len } => {
                let guarded_lens = collect_guarded_write_lens(cx, writes, Some(len));
                if is_guarded_nonneg_small(offset, &guarded_lens, 6) {
                    let word_end = SymExpr::add_const(cx, offset.clone(), U256::from(32));
                    if guarded_expr_ge(len, &word_end, &guarded_lens) {
                        let target =
                            SymExpr::binop(cx, SymBinOp::Add, base_offset.clone(), offset.clone());
                        return find_exact_memory_word_write(cx, writes, &target);
                    }
                }
                None
            }
            SymBytesKind::SymbolicConcat(parts) => {
                let mut starts = Vec::with_capacity(parts.len());
                let mut lens = Vec::with_capacity(parts.len());
                let mut cursor = SymExpr::zero(cx);
                for part in parts {
                    starts.push(cursor.clone());
                    let part_len = part.len_expr(cx);
                    cursor = SymExpr::binop(cx, SymBinOp::Add, cursor, part_len.clone());
                    lens.push(part_len);
                }

                // Exact match on a concrete or symbolic part boundary.
                for idx in 0..parts.len() {
                    if let Some(diff) = offset.constant_difference(&starts[idx]) {
                        if diff.is_zero() && matches!(parts[idx].kind(), SymBytesKind::Word(_)) {
                            let zero = SymExpr::zero(cx);
                            return parts[idx].try_aligned_word_at_expr(cx, &zero);
                        }
                        if let Some(const_len) = parts[idx].concrete_len()
                            && let Ok(diff_usize) = usize::try_from(diff)
                            && diff_usize.checked_add(32).is_some_and(|end| end <= const_len)
                        {
                            return Some(parts[idx].word_at(cx, diff_usize));
                        }
                    }
                }

                // Direct match on a `WordArray` part when `offset - starts[idx]` is a multiple of
                // 32.
                for idx in 0..parts.len() {
                    if !matches!(parts[idx].kind(), SymBytesKind::WordArray { .. }) {
                        continue;
                    }
                    let rel =
                        SymExpr::binop(cx, SymBinOp::Sub, offset.clone(), starts[idx].clone());
                    if !expr_is_multiple_of_32(&rel) {
                        continue;
                    }
                    let word = parts[idx].try_aligned_word_at_expr(cx, &rel)?;
                    let at_or_after =
                        SymBoolExpr::cmp(cx, SymCmpOp::Uge, offset.clone(), starts[idx].clone());
                    if idx + 1 == parts.len() && at_or_after.as_const() == Some(true) {
                        return Some(word);
                    }
                    let before_end =
                        SymBoolExpr::cmp(cx, SymCmpOp::Ult, rel.clone(), lens[idx].clone());
                    let in_part = SymBoolExpr::and(cx, vec![at_or_after, before_end]);
                    if in_part.as_const() == Some(true) {
                        return Some(word);
                    }
                    if idx + 1 == parts.len()
                        && let Some(start_const) = starts[idx].as_const()
                        && start_const <= U256::from(4096)
                    {
                        let fallback = self.unaligned_word_at_expr(cx, offset);
                        return Some(SymExpr::ite(cx, in_part, word, fallback));
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Reads the byte at `offset + delta`, which is zero when the sum passes `2^256`.
    pub(crate) fn byte_dynamic_with_delta(
        &self,
        cx: &mut SymCx,
        offset: &SymExpr,
        delta: usize,
    ) -> SymExpr {
        if self.has_symbolic_len() {
            let delta = SymExpr::constant(cx, U256::from(delta));
            let (target, in_range) = self.checked_offset(cx, offset, &delta);
            return self.byte_at_checked_offset(cx, &target, in_range);
        }
        let offsets = offset.possible_values(0..self.len().saturating_sub(delta));
        offset.select_value(cx, offsets, |cx, offset| self.byte(cx, offset + delta))
    }

    /// Reads the byte `offset` bytes into a slice of this buffer that starts at `base`.
    fn byte_in_slice(&self, cx: &mut SymCx, base: &SymExpr, offset: &SymExpr) -> SymExpr {
        let (target, in_range) = self.slice_source(cx, base, offset);
        self.byte_at_checked_offset(cx, &target, in_range)
    }

    /// Reads the byte at `target` if `in_range` holds, and zero otherwise.
    fn byte_at_checked_offset(
        &self,
        cx: &mut SymCx,
        target: &SymExpr,
        in_range: SymBoolExpr,
    ) -> SymExpr {
        if in_range.as_const() == Some(false) {
            return SymExpr::zero(cx);
        }
        let byte = self.byte_at_expr(cx, target);
        let zero = SymExpr::zero(cx);
        SymExpr::ite(cx, in_range, byte, zero)
    }

    /// Returns `base + offset` for an `offset` inside a slice that starts at `base`, with the
    /// condition that the sum does not wrap.
    ///
    /// Every slice length is below `2^64`, so an in-bounds `offset` cannot wrap a small `base`.
    fn slice_source(
        &self,
        cx: &mut SymCx,
        base: &SymExpr,
        offset: &SymExpr,
    ) -> (SymExpr, SymBoolExpr) {
        if self.is_small_offset(cx, base) {
            let sum = SymExpr::binop(cx, SymBinOp::Add, base.clone(), offset.clone());
            return (sum, SymBoolExpr::constant(cx, true));
        }
        self.checked_offset(cx, base, offset)
    }

    /// Returns `base + offset` with the condition that the sum does not wrap.
    ///
    /// The EVM reads zeros past the end of calldata, code, and return data, so a sum that passes
    /// `2^256` must read zero instead of wrapping around to the start of the buffer. The condition
    /// folds to a constant when the operands already decide it.
    fn checked_offset(
        &self,
        cx: &mut SymCx,
        base: &SymExpr,
        offset: &SymExpr,
    ) -> (SymExpr, SymBoolExpr) {
        let sum = SymExpr::binop(cx, SymBinOp::Add, base.clone(), offset.clone());
        let in_range = if self.is_small_offset(cx, base) && self.is_small_offset(cx, offset) {
            SymBoolExpr::constant(cx, true)
        } else if let Some(offset) = offset.as_const() {
            SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, base, U256::MAX - offset)
        } else if let Some(base) = base.as_const() {
            SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, offset, U256::MAX - base)
        } else {
            SymBoolExpr::cmp(cx, SymCmpOp::Uge, sum.clone(), base.clone())
        };
        (sum, in_range)
    }

    /// Returns whether `offset` is provably below `2^128`, because it is built from small
    /// constants and the bounded lengths of this buffer.
    fn is_small_offset(&self, cx: &mut SymCx, offset: &SymExpr) -> bool {
        if offset.as_const().is_some() {
            return is_guarded_nonneg_small(offset, &[], 1);
        }
        let mut lens = Vec::new();
        self.collect_bounded_lens(cx, &mut lens);
        is_guarded_nonneg_small(offset, &lens, 6)
    }

    /// Collects the symbolic lengths in this buffer, which the ABI encoder and the memory guards
    /// keep below `2^64`.
    fn collect_bounded_lens(&self, cx: &mut SymCx, lens: &mut Vec<SymExpr>) {
        match self.kind() {
            SymBytesKind::ByteArray { len, .. } => lens.push(len.clone()),
            SymBytesKind::WordArray { .. } | SymBytesKind::MemorySlice { .. } => {
                lens.push(self.len_expr(cx));
            }
            SymBytesKind::SymbolicSlice { bytes, len, .. } => {
                lens.push(len.clone());
                bytes.collect_bounded_lens(cx, lens);
            }
            SymBytesKind::Zeroed { bytes, .. } => bytes.collect_bounded_lens(cx, lens),
            SymBytesKind::SymbolicConcat(parts) => {
                for part in parts {
                    part.collect_bounded_lens(cx, lens);
                }
            }
            SymBytesKind::Concrete(_)
            | SymBytesKind::Exprs(_)
            | SymBytesKind::Word(_)
            | SymBytesKind::Concat(_)
            | SymBytesKind::Slice { .. }
            | SymBytesKind::Sized { .. } => {}
        }
    }

    pub(crate) fn slice_concrete(&self, cx: &mut SymCx, offset: usize, len: usize) -> Self {
        if len == 0 {
            return Self::empty(cx);
        }
        if let Some(self_len) = self.concrete_len() {
            // Bytes past the end read as zero; this also keeps `offset + idx` below from
            // overflowing.
            if offset >= self_len {
                return Self::concrete(cx, vec![0; len]);
            }
            if offset == 0 && len == self_len {
                return self.clone();
            }
        }
        match self.kind() {
            SymBytesKind::Concrete(bytes) => {
                let out = if offset.checked_add(len).is_some_and(|end| end <= bytes.len()) {
                    bytes[offset..offset + len].to_vec()
                } else {
                    (0..len)
                        .map(|idx| bytes.get(offset + idx).copied().unwrap_or_default())
                        .collect()
                };
                Self::concrete(cx, out)
            }
            SymBytesKind::Exprs(bytes) => {
                let bytes = (0..len)
                    .map(|idx| {
                        bytes.get(offset + idx).cloned().unwrap_or_else(|| SymExpr::zero(cx))
                    })
                    .collect();
                Self::exprs(cx, bytes)
            }
            SymBytesKind::Word(word) if offset == 0 && len == 32 => Self::word(cx, word.clone()),
            // A read past the end of the slice must not see the bytes that follow it.
            SymBytesKind::Slice { bytes, offset: base_offset, len: slice_len }
                if len <= *slice_len - offset
                    && let Some(offset) = concrete_offset(base_offset, offset) =>
            {
                bytes.slice_concrete(cx, offset, len)
            }
            SymBytesKind::Word(_)
            | SymBytesKind::Sized { .. }
            | SymBytesKind::Slice { .. }
            | SymBytesKind::ByteArray { .. }
            | SymBytesKind::WordArray { .. }
            | SymBytesKind::SymbolicSlice { .. }
            | SymBytesKind::SymbolicConcat(_)
            | SymBytesKind::Zeroed { .. }
            | SymBytesKind::MemorySlice { .. } => {
                let offset = SymExpr::constant(cx, U256::from(offset));
                Self::slice_node(cx, self.clone(), offset, len)
            }
            SymBytesKind::Concat(values) => {
                let mut taken = 0;
                let mut out = Vec::new();
                for (bytes, offset, take) in concat_ranges(values, offset, len) {
                    out.push(bytes.slice_concrete(cx, offset, take));
                    taken += take;
                }
                if taken != len {
                    out.push(Self::concrete(cx, vec![0; len - taken]));
                }
                Self::concat(cx, out)
            }
        }
    }

    pub(crate) fn read_offset(&self, cx: &mut SymCx, offset: SymExpr, len: usize) -> Self {
        Self::slice(cx, self.clone(), offset, len)
    }

    pub(crate) fn try_word_at(&self, cx: &mut SymCx, offset: usize) -> Option<SymExpr> {
        if self.has_symbolic_len() {
            let offset = SymExpr::constant(cx, U256::from(offset));
            return self.try_aligned_word_at_expr(cx, &offset);
        }
        if offset >= self.len() {
            return Some(SymExpr::zero(cx));
        }
        if let Some(word) = self.word_fragment_at(cx, offset, 32, 0) {
            return Some(word);
        }

        if let SymBytesKind::Slice { bytes, offset: base_offset, len } = self.kind()
            && offset.checked_add(32).is_some_and(|end| end <= *len)
            && let Some(base_offset) = concrete_offset(base_offset, offset)
        {
            return bytes.try_word_at(cx, base_offset);
        }
        None
    }

    pub(crate) fn word_at(&self, cx: &mut SymCx, offset: usize) -> SymExpr {
        if self.has_symbolic_len() {
            let offset = SymExpr::constant(cx, U256::from(offset));
            return self.word_at_expr(cx, &offset);
        }
        if let Some(word) = self.try_word_at(cx, offset) {
            return word;
        }
        let bytes = (0..32).map(|idx| self.byte(cx, offset + idx)).collect::<Vec<_>>();
        SymExpr::from_bytes(cx, bytes)
    }

    pub(crate) fn right_aligned_word(&self, cx: &mut SymCx, offset: usize, len: usize) -> SymExpr {
        debug_assert!(len <= 32);
        let len = len.min(32);
        if let Some(self_len) = self.concrete_len()
            && offset >= self_len
        {
            return SymExpr::zero(cx);
        }
        if let Some(word) = self.word_fragment_at(cx, offset, len, 32 - len) {
            return word;
        }

        let mut bytes = vec![SymExpr::zero(cx); 32 - len];
        bytes.extend((0..len).map(|idx| self.byte(cx, offset + idx)));
        SymExpr::from_bytes(cx, bytes)
    }

    pub(crate) fn try_word_fragment_at(
        &self,
        cx: &mut SymCx,
        offset: usize,
        len: usize,
    ) -> Option<SymExpr> {
        if self.has_symbolic_len() {
            return None;
        }
        if offset >= self.len() {
            return Some(SymExpr::zero(cx));
        }
        self.word_fragment_at(cx, offset, len, 0)
    }

    fn word_fragment_at(
        &self,
        cx: &mut SymCx,
        offset: usize,
        len: usize,
        out_offset: usize,
    ) -> Option<SymExpr> {
        debug_assert!(len <= 32);
        debug_assert!(out_offset <= 32);
        debug_assert!(out_offset + len <= 32);

        if len == 0 {
            return Some(SymExpr::zero(cx));
        }

        match self.kind() {
            SymBytesKind::Concrete(bytes) => {
                let mut word = [0u8; 32];
                if offset < bytes.len() {
                    let take = (bytes.len() - offset).min(len);
                    word[out_offset..out_offset + take]
                        .copy_from_slice(&bytes[offset..offset + take]);
                }
                Some(SymExpr::constant(cx, U256::from_be_bytes(word)))
            }
            SymBytesKind::Word(word) => {
                Self::word_expr_fragment(cx, word.clone(), offset, len, out_offset)
            }
            SymBytesKind::Slice { bytes, offset: base_offset, len: slice_len } => {
                let available = slice_len.saturating_sub(offset).min(len);
                if available == 0 {
                    return Some(SymExpr::zero(cx));
                }
                let offset = concrete_offset(base_offset, offset)?;
                bytes.word_fragment_at(cx, offset, available, out_offset)
            }
            SymBytesKind::Concat(values) => {
                let mut out_offset = out_offset;
                let mut out = SymExpr::zero(cx);
                for (bytes, offset, take) in concat_ranges(values, offset, len) {
                    let fragment = bytes.word_fragment_at(cx, offset, take, out_offset)?;
                    out = SymExpr::binop(cx, SymBinOp::Or, out, fragment);
                    out_offset += take;
                }
                Some(out)
            }
            SymBytesKind::Exprs(_)
            | SymBytesKind::Sized { .. }
            | SymBytesKind::ByteArray { .. }
            | SymBytesKind::WordArray { .. }
            | SymBytesKind::SymbolicSlice { .. }
            | SymBytesKind::SymbolicConcat(_)
            | SymBytesKind::Zeroed { .. }
            | SymBytesKind::MemorySlice { .. } => None,
        }
    }

    fn word_expr_fragment(
        cx: &mut SymCx,
        word: SymExpr,
        offset: usize,
        len: usize,
        out_offset: usize,
    ) -> Option<SymExpr> {
        let len = 32usize.checked_sub(offset)?.min(len);
        if len == 0 {
            return Some(SymExpr::zero(cx));
        }
        if offset == 0 && len == 32 && out_offset == 0 {
            return Some(word);
        }

        let src_trailing_bits = (32 - (offset + len)) * 8;
        let dst_trailing_bits = (32 - (out_offset + len)) * 8;
        let mask = mask_bits(U256::MAX, len * 8);

        let src_trailing_bits = SymExpr::constant(cx, U256::from(src_trailing_bits));
        let expr = SymExpr::binop(cx, SymBinOp::Shr, word, src_trailing_bits);
        let mask = SymExpr::constant(cx, mask);
        let expr = SymExpr::binop(cx, SymBinOp::And, expr, mask);
        let dst_trailing_bits = SymExpr::constant(cx, U256::from(dst_trailing_bits));
        Some(SymExpr::binop(cx, SymBinOp::Shl, expr, dst_trailing_bits))
    }

    /// Returns `true` if the observable bytes depend on an unresolved `GAS` / `gasleft()` value.
    ///
    /// Only the represented byte range is inspected: bytes of a backing value that a slice or a
    /// `max_size` bound excludes are never reachable and do not taint the result. A gas-dependent
    /// slice offset or dynamic size always taints, because the byte layout itself would then
    /// depend on gas.
    pub(crate) fn contains_gasleft(&self, cx: &mut SymCx) -> bool {
        if self.shape_depends_on_gasleft() {
            return true;
        }
        // Fast structural pre-check: without a gas-dependent backing value nothing can be tainted.
        if !self.backing_contains_gasleft() {
            return false;
        }
        if self.has_symbolic_len() {
            return true;
        }
        (0..self.len()).any(|offset| self.byte(cx, offset).contains_gasleft())
    }

    /// Returns `true` if a slice offset or dynamic size anywhere in the tree mentions `gasleft()`.
    fn shape_depends_on_gasleft(&self) -> bool {
        match self.kind() {
            SymBytesKind::Concrete(_) | SymBytesKind::Exprs(_) | SymBytesKind::Word(_) => false,
            SymBytesKind::Concat(parts) | SymBytesKind::SymbolicConcat(parts) => {
                parts.iter().any(Self::shape_depends_on_gasleft)
            }
            SymBytesKind::Slice { bytes, offset, .. } => {
                offset.contains_gasleft() || bytes.shape_depends_on_gasleft()
            }
            SymBytesKind::Sized { bytes, size, .. } => {
                size.contains_gasleft() || bytes.shape_depends_on_gasleft()
            }
            SymBytesKind::ByteArray { len, padded_len, .. } => {
                len.contains_gasleft() || padded_len.contains_gasleft()
            }
            SymBytesKind::WordArray { elem_len, .. } => elem_len.contains_gasleft(),
            SymBytesKind::SymbolicSlice { bytes, offset, len }
            | SymBytesKind::Zeroed { bytes, offset, len } => {
                offset.contains_gasleft()
                    || len.contains_gasleft()
                    || bytes.shape_depends_on_gasleft()
            }
            SymBytesKind::MemorySlice { writes, offset, len } => {
                offset.contains_gasleft()
                    || len.contains_gasleft()
                    || writes.iter().any(|write| {
                        write.offset.contains_gasleft() || write.bytes.shape_depends_on_gasleft()
                    })
            }
        }
    }

    /// Returns `true` if any backing value, observable or not, mentions `gasleft()`.
    fn backing_contains_gasleft(&self) -> bool {
        match self.kind() {
            SymBytesKind::Concrete(_)
            | SymBytesKind::ByteArray { .. }
            | SymBytesKind::WordArray { .. } => false,
            SymBytesKind::Exprs(bytes) => bytes.iter().any(SymExpr::contains_gasleft),
            SymBytesKind::Word(word) => word.contains_gasleft(),
            SymBytesKind::Concat(parts) | SymBytesKind::SymbolicConcat(parts) => {
                parts.iter().any(Self::backing_contains_gasleft)
            }
            SymBytesKind::Slice { bytes, .. }
            | SymBytesKind::Sized { bytes, .. }
            | SymBytesKind::SymbolicSlice { bytes, .. }
            | SymBytesKind::Zeroed { bytes, .. } => bytes.backing_contains_gasleft(),
            SymBytesKind::MemorySlice { writes, .. } => {
                writes.iter().any(|write| write.bytes.backing_contains_gasleft())
            }
        }
    }

    pub(crate) fn materialize(&self, cx: &mut SymCx) -> Vec<SymExpr> {
        debug_assert!(!self.has_symbolic_len(), "cannot materialize symbolic-length SymBytes");
        (0..self.len()).map(|idx| self.byte(cx, idx)).collect()
    }

    pub(crate) fn same_bytes(&self, cx: &mut SymCx, other: &Self) -> bool {
        if self == other {
            return true;
        }
        let (Some(left_len), Some(right_len)) = (self.concrete_len(), other.concrete_len()) else {
            return false;
        };
        left_len == right_len && (0..left_len).all(|idx| self.byte(cx, idx) == other.byte(cx, idx))
    }

    pub(crate) fn prefix_condition(&self, cx: &mut SymCx, prefix: &Self) -> Option<SymBoolExpr> {
        let prefix_len = prefix.concrete_len()?;
        if let Some(self_len) = self.concrete_len()
            && prefix_len > self_len
        {
            return None;
        }
        let mut conditions = Vec::new();
        for idx in 0..prefix_len {
            let actual = self.byte(cx, idx);
            let expected = prefix.byte(cx, idx);
            if actual == expected {
                continue;
            }
            match (actual.as_const(), expected.as_const()) {
                (Some(actual), Some(expected)) if actual.to::<u8>() == expected.to::<u8>() => {}
                (Some(_), Some(_)) => return None,
                _ => conditions.push(SymBoolExpr::eq(cx, actual, expected)),
            }
        }
        Some(SymBoolExpr::and(cx, conditions))
    }

    pub(crate) fn eval_model<M: SymbolicModelLookup + ?Sized>(
        &self,
        cx: &mut SymCx,
        model: &M,
    ) -> Result<Vec<u8>, SymbolicError> {
        match self.kind() {
            SymBytesKind::Concrete(bytes) => Ok(bytes.clone()),
            _ if let Some(len) = self.concrete_len() => {
                (0..len).map(|idx| Ok(self.byte(cx, idx).eval_model(model)?.to::<u8>())).collect()
            }
            _ => {
                let len = self.len_expr(cx).eval_model(model)?;
                let len = usize::try_from(len)
                    .ok()
                    .filter(|len| *len <= MAX_UNBOUNDED_REPLAY_BYTES)
                    .ok_or(SymbolicError::ReplayLengthLimit(
                        "symbolic dynamic bytes length exceeds replay materialization limit",
                    ))?;
                (0..len).map(|idx| Ok(self.byte(cx, idx).eval_model(model)?.to::<u8>())).collect()
            }
        }
    }

    pub(crate) fn concrete_bytes(
        &self,
        cx: &mut SymCx,
        reason: &'static str,
    ) -> Result<Vec<u8>, SymbolicError> {
        let Some(len) = self.concrete_len() else {
            return Err(SymbolicError::Unsupported(reason));
        };
        let mut out = Vec::with_capacity(len);
        self.append_concrete_range(cx, 0, len, &mut out, reason)?;
        Ok(out)
    }

    fn append_concrete_range(
        &self,
        cx: &mut SymCx,
        offset: usize,
        len: usize,
        out: &mut Vec<u8>,
        reason: &'static str,
    ) -> Result<(), SymbolicError> {
        if len == 0 {
            return Ok(());
        }

        match self.kind() {
            SymBytesKind::Concrete(bytes) => {
                let bytes = bytes.get(offset..).unwrap_or_default();
                let take = bytes.len().min(len);
                out.extend_from_slice(&bytes[..take]);
                out.resize(out.len() + len - take, 0);
            }
            SymBytesKind::Exprs(bytes) => {
                for idx in 0..len {
                    let Some(byte) = offset.checked_add(idx).and_then(|idx| bytes.get(idx)) else {
                        out.push(0);
                        continue;
                    };
                    let Some(byte) = byte.as_const() else {
                        return Err(SymbolicError::Unsupported(reason));
                    };
                    out.push(byte.to::<u8>());
                }
            }
            SymBytesKind::Concat(values) => {
                let mut taken = 0;
                for (bytes, offset, take) in concat_ranges(values, offset, len) {
                    bytes.append_concrete_range(cx, offset, take, out, reason)?;
                    taken += take;
                }
                out.resize(out.len() + len - taken, 0);
            }
            SymBytesKind::Slice { len: slice_len, .. } if offset >= *slice_len => {
                out.resize(out.len() + len, 0);
            }
            SymBytesKind::Slice { bytes, offset: base_offset, len: slice_len }
                if let Some(base_offset) = concrete_offset(base_offset, offset) =>
            {
                let take = (*slice_len - offset).min(len);
                bytes.append_concrete_range(cx, base_offset, take, out, reason)?;
                out.resize(out.len() + len - take, 0);
            }
            _ => {
                let bytes = self.slice_concrete(cx, offset, len).materialize(cx);
                out.extend(concrete_expr_bytes(&bytes, reason)?);
            }
        }
        Ok(())
    }
}

/// Returns `base + offset` for a constant `base` that fits a `usize`.
fn concrete_offset(base: &SymExpr, offset: usize) -> Option<usize> {
    usize::try_from(base.eval()?).ok()?.checked_add(offset)
}

/// Reads and ABI-normalizes element `word_idx` from a symbolic `WordArray`, returning zero past
/// `elem_len`.
fn word_array_elem(
    cx: &mut SymCx,
    array: Symbol,
    elem_len: &SymExpr,
    elem_kind: SymWordElementKind,
    word_idx: &SymExpr,
) -> SymExpr {
    let in_bounds = SymBoolExpr::cmp(cx, SymCmpOp::Ult, word_idx.clone(), elem_len.clone());
    match in_bounds.as_const() {
        Some(false) => SymExpr::zero(cx),
        Some(true) => {
            let raw = SymExpr::array_select_word(cx, array, word_idx.clone());
            elem_kind.normalize(cx, raw)
        }
        None => {
            let raw = SymExpr::array_select_word(cx, array, word_idx.clone());
            let normalized = elem_kind.normalize(cx, raw);
            let zero = SymExpr::zero(cx);
            SymExpr::ite(cx, in_bounds, normalized, zero)
        }
    }
}

/// Returns whether `expr` is provably a multiple of 32 (low 5 bits are always zero).
pub(crate) fn expr_is_multiple_of_32(expr: &SymExpr) -> bool {
    match expr.kind() {
        SymExprKind::Const(value) => (*value & U256::from(31)).is_zero(),
        SymExprKind::BinOp(SymBinOp::Shl, _, shift) => {
            shift.as_const().and_then(|s| usize::try_from(s).ok()).is_some_and(|s| s >= 5)
        }
        SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
            expr_is_multiple_of_32(left) || expr_is_multiple_of_32(right)
        }
        SymExprKind::BinOp(SymBinOp::Add | SymBinOp::Sub, left, right) => {
            expr_is_multiple_of_32(left) && expr_is_multiple_of_32(right)
        }
        SymExprKind::BinOp(SymBinOp::And, left, right) => {
            expr_is_multiple_of_32(left) || expr_is_multiple_of_32(right)
        }
        _ => false,
    }
}

/// Returns whether `byte_len` represents `elem_len * 32` (`elem_len << 5` or `elem_len * 32`).
fn expr_is_elem_len_times_32(byte_len: &SymExpr, elem_len: &SymExpr) -> bool {
    match byte_len.kind() {
        SymExprKind::BinOp(SymBinOp::Shl, inner, shift) => {
            inner == elem_len && shift.as_const() == Some(U256::from(5))
        }
        SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
            (left == elem_len && right.as_const() == Some(U256::from(32)))
                || (right == elem_len && left.as_const() == Some(U256::from(32)))
        }
        _ => false,
    }
}

/// Returns each part of `values` that overlaps the `len` bytes at `offset`, with the offset and
/// length of the overlap within the part.
fn concat_ranges(
    values: &[SymBytes],
    mut offset: usize,
    mut len: usize,
) -> impl Iterator<Item = (&SymBytes, usize, usize)> {
    values.iter().filter_map(move |bytes| {
        if len == 0 {
            return None;
        }
        let bytes_len = bytes.len();
        if offset >= bytes_len {
            offset -= bytes_len;
            return None;
        }
        let range = (bytes, offset, (bytes_len - offset).min(len));
        len -= range.2;
        offset = 0;
        Some(range)
    })
}
