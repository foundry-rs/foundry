use super::*;

#[derive(Clone, Debug)]
pub(crate) struct SymCalldata {
    size: usize,
    size_word: SymExpr,
    bytes: SymBytes,
}

impl SymCalldata {
    pub(crate) fn from_bytes(cx: &mut SymCx, bytes: SymBytes) -> Self {
        let size = bytes.len();
        Self { size_word: SymExpr::constant(cx, U256::from(size)), size, bytes }
    }

    /// Calldata of a symbolic length of at most `bytes.len()`, whose bytes past its end are zero.
    pub(crate) fn with_size_word(bytes: SymBytes, size_word: SymExpr) -> Self {
        Self { size: bytes.len(), size_word, bytes }
    }

    /// Unbounded symbolic-length calldata backed by symbolic arrays.
    pub(crate) fn with_symbolic_bytes(bytes: SymBytes, size_word: SymExpr) -> Self {
        Self { size: bytes.concrete_len().unwrap_or(0), size_word, bytes }
    }

    pub(crate) fn has_symbolic_len(&self) -> bool {
        self.bytes.has_symbolic_len()
    }

    pub(crate) const fn max_len(&self) -> usize {
        self.size
    }

    pub(crate) fn size_word(&self) -> SymExpr {
        self.size_word.clone()
    }

    pub(crate) fn load_word(&self, cx: &mut SymCx, offset: SymExpr) -> SymExpr {
        if self.has_symbolic_len() {
            return self.bytes.word_at_expr(cx, &offset);
        }
        if let Some(offset) = offset.as_const() {
            return match usize::try_from(offset) {
                Ok(offset) => self.bytes.word_at(cx, offset),
                Err(_) => SymExpr::zero(cx),
            };
        }
        let offsets = offset.possible_values(0..self.size);
        offset.select_value(cx, offsets, |cx, offset| self.bytes.word_at(cx, offset))
    }

    /// Loads the word at `offset`, which the symbolic size of this calldata covers on the path.
    pub(crate) fn load_covered_word(&self, cx: &mut SymCx, offset: usize) -> SymExpr {
        self.bytes.without_size().word_at(cx, offset)
    }

    pub(crate) fn read_bytes_offset(
        &self,
        cx: &mut SymCx,
        offset: SymExpr,
        size: usize,
    ) -> SymBytes {
        self.bytes.read_offset(cx, offset, size)
    }

    /// Returns the condition for this calldata to start with `prefix`, or `None` when it cannot.
    /// Its size must cover `prefix`, as bytes past a symbolic size read as zero.
    pub(crate) fn prefix_condition(
        &self,
        cx: &mut SymCx,
        prefix: &SymBytes,
    ) -> Option<SymBoolExpr> {
        let bytes = self.bytes.prefix_condition(cx, prefix)?;
        let len = U256::from(prefix.len());
        let size = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Uge, &self.size_word, len);
        Some(SymBoolExpr::and(cx, vec![size, bytes]))
    }

    /// Returns the condition for this calldata to equal `data`, or `None` when it cannot.
    pub(crate) fn eq_condition(&self, cx: &mut SymCx, data: &SymBytes) -> Option<SymBoolExpr> {
        let size = SymBoolExpr::eq_word_const(cx, &self.size_word, U256::from(data.len()));
        if size.as_const() == Some(false) {
            return None;
        }
        let bytes = self.bytes.prefix_condition(cx, data)?;
        Some(SymBoolExpr::and(cx, vec![size, bytes]))
    }

    /// Reads a symbolic-length slice of calldata without materializing concrete bytes.
    pub(crate) fn read_bytes_symbolic_len(
        &self,
        cx: &mut SymCx,
        offset: SymExpr,
        size: SymExpr,
    ) -> SymBytes {
        SymBytes::symbolic_slice(cx, self.bytes.clone(), offset, size)
    }
}

impl BoundedCopySize {
    pub(crate) fn expand_memory(&self, cx: &mut SymCx, memory: &mut SymMemory, offset: SymExpr) {
        let size = self.size_word(cx);
        memory.expand_range(cx, offset, size);
    }

    pub(crate) fn read_from_memory(
        &self,
        cx: &mut SymCx,
        state: &PathState,
        offset: SymExpr,
    ) -> SymBytes {
        let offset = state.memory_offset(offset);
        match self {
            Self::Concrete(size) => state.memory.read_bytes_offset(cx, offset, *size),
            Self::Symbolic { size, max_size } => {
                state.memory.read_bytes_symbolic_size(cx, offset, size.clone(), *max_size)
            }
            Self::UnboundedSymbolic(size) => {
                state.memory.read_bytes_symbolic_len(cx, offset.word, size.clone())
            }
        }
    }

    pub(crate) fn parts(&self, cx: &mut SymCx) -> (SymExpr, usize, bool) {
        match self {
            Self::Concrete(size) => (SymExpr::constant(cx, U256::from(*size)), *size, false),
            Self::Symbolic { size, max_size } => (size.clone(), *max_size, true),
            Self::UnboundedSymbolic(size) => (size.clone(), 0, true),
        }
    }

    pub(crate) fn size_word(&self, cx: &mut SymCx) -> SymExpr {
        self.parts(cx).0
    }

    pub(crate) fn calldata(&self, cx: &mut SymCx, input: SymBytes) -> SymCalldata {
        match self {
            Self::Concrete(_) => SymCalldata::from_bytes(cx, input),
            Self::Symbolic { size, .. } => SymCalldata::with_size_word(input, size.clone()),
            Self::UnboundedSymbolic(size) => SymCalldata::with_symbolic_bytes(input, size.clone()),
        }
    }
}
