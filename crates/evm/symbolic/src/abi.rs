use super::{runtime::*, *};

#[derive(Clone, Debug)]
pub(super) struct SymbolicCalldata {
    bytes: SymBytes,
    inputs: Vec<SymbolicInput>,
    constraints: Vec<SymBoolExpr>,
    /// Symbolic length of the calldata, at most `bytes.len()`, when it is not fixed.
    size: Option<SymExpr>,
}

impl SymbolicCalldata {
    pub(super) fn variants(
        function: &Function,
        config: &SymbolicConfig,
        cx: &mut SymCx,
    ) -> Result<Vec<Self>, SymbolicError> {
        Self::variants_with_prefix(function, config, cx, "calldata")
    }

    pub(super) fn selector_only(
        cx: &mut SymCx,
        function: &Function,
    ) -> Result<Self, SymbolicError> {
        if !function.inputs.is_empty() {
            return Err(SymbolicError::UnsupportedAbi(format!(
                "symbolic invariant `{}` must take no parameters",
                function.name
            )));
        }
        Ok(Self {
            bytes: SymBytes::concrete(cx, function.selector().to_vec()),
            inputs: Vec::new(),
            constraints: Vec::new(),
            size: None,
        })
    }

    /// Builds `len` bytes of unconstrained raw calldata that is not tied to any ABI.
    pub(super) fn raw(cx: &mut SymCx, len: usize, prefix: &str) -> Self {
        let words = (0..len.div_ceil(32))
            .map(|idx| {
                let word = SymExpr::var(cx, &format!("{prefix}_raw{len}_{idx}"));
                SymBytes::word(cx, word)
            })
            .collect::<Vec<_>>();
        let bytes = SymBytes::concat(cx, words);
        let bytes = bytes.slice_concrete(cx, 0, len);
        Self { bytes, inputs: Vec::new(), constraints: Vec::new(), size: None }
    }

    /// Builds unconstrained raw calldata of a symbolic length of at most `max` bytes, whose
    /// bytes past its end read as zero.
    pub(super) fn symbolic_size(cx: &mut SymCx, max: usize, prefix: &str) -> Self {
        let Self { bytes, .. } = Self::raw(cx, max, prefix);
        let size = SymExpr::var(cx, &format!("{prefix}_size"));
        let fits = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &size, U256::from(max));
        let bytes = SymBytes::sized(cx, bytes, size.clone(), max);
        Self { bytes, inputs: Vec::new(), constraints: vec![fits], size: Some(size) }
    }

    pub(super) fn variants_with_prefix(
        function: &Function,
        config: &SymbolicConfig,
        cx: &mut SymCx,
        prefix: &str,
    ) -> Result<Vec<Self>, SymbolicError> {
        let variant_limit = calldata_variant_limit(config);
        let mut builder = SymbolicAbiBuilder { config, cx };
        let mut variants = vec![(SymbolicAbiState::default(), Vec::new())];
        for (idx, input) in function.inputs.iter().enumerate() {
            let ty = input.selector_type();
            let mut next_variants = Vec::new();
            for (state, inputs) in variants {
                for (state, input) in SymbolicInput::variants(
                    &mut builder,
                    state,
                    prefix,
                    idx,
                    Some(input.name.as_str()),
                    ty.as_ref(),
                )? {
                    let mut inputs = inputs.clone();
                    inputs.push(input);
                    push_variant(&mut next_variants, (state, inputs), variant_limit)?;
                }
            }
            variants = next_variants;
        }

        validate_positional_dynamic_lengths(
            config,
            variants.iter().map(|(state, _)| state.positional_dynamic_index).max().unwrap_or(0),
        )?;

        // Explore equal-address cases as variants sharing a representative account.
        let mut partitioned = Vec::new();
        for (state, inputs) in variants {
            let address_indices = inputs
                .iter()
                .enumerate()
                .filter_map(|(idx, input)| match input.value {
                    SymbolicAbiValue::Address { .. } => Some(idx),
                    _ => None,
                })
                .collect::<Vec<_>>();
            for partition in set_partitions(address_indices.len(), variant_limit)? {
                let mut state = state.clone();
                let mut inputs = inputs.clone();
                let mut representatives = Vec::with_capacity(partition.len());
                for block in partition {
                    let representative = match &inputs[address_indices[block[0]]].value {
                        SymbolicAbiValue::Address { word } => word.clone(),
                        _ => unreachable!("address index must refer to an address input"),
                    };
                    for member in block {
                        let replaced = match &mut inputs[address_indices[member]].value {
                            SymbolicAbiValue::Address { word } => {
                                let replaced = word.clone();
                                *word = representative.clone();
                                replaced
                            }
                            _ => unreachable!("address index must refer to an address input"),
                        };
                        if replaced != representative {
                            for constraint in &mut state.constraints {
                                *constraint = constraint.fold_exprs(builder.cx, &mut |_, expr| {
                                    if expr == replaced { representative.clone() } else { expr }
                                });
                            }
                        }
                    }
                    representatives.push(representative);
                }
                for (idx, representative) in representatives.iter().enumerate() {
                    for other in &representatives[idx + 1..] {
                        let eq = SymBoolExpr::eq(builder.cx, representative.clone(), other.clone());
                        state.constraints.push(eq.not(builder.cx));
                    }
                }
                push_variant(&mut partitioned, (state, inputs), variant_limit)?;
            }
        }

        let mut out = Vec::with_capacity(partitioned.len());
        for (state, inputs) in partitioned {
            let selector = SymBytes::concrete(builder.cx, function.selector().to_vec());
            let encoded = builder.encode_sequence(inputs.iter().map(|input| &input.value));
            let bytes = SymBytes::concat(builder.cx, [selector, encoded]);
            if bytes.len() > config.max_calldata_bytes as usize {
                return Err(SymbolicError::Unsupported(
                    "symbolic calldata size exceeds configured max",
                ));
            }

            out.push(Self { bytes, inputs, constraints: state.constraints, size: None });
        }
        Ok(out)
    }

    /// Builds the calldata shapes of a contract ABI, as Halmos `createCalldata` does: empty
    /// calldata for `receive` and `fallback`, a selector outside the ABI with arbitrary bytes for
    /// `fallback`, and each function with symbolic arguments. View and pure functions are left
    /// out unless `include_view` is set.
    pub(super) fn contract_variants(
        abi: &JsonAbi,
        include_view: bool,
        config: &SymbolicConfig,
        cx: &mut SymCx,
        prefix: &str,
    ) -> Result<Vec<Self>, SymbolicError> {
        let max_len = config.max_calldata_bytes as usize;
        if max_len < 4 {
            return Err(SymbolicError::Unsupported(
                "symbolic calldata size exceeds configured max",
            ));
        }
        let empty = Self {
            bytes: SymBytes::empty(cx),
            inputs: Vec::new(),
            constraints: Vec::new(),
            size: None,
        };

        let mut builder = SymbolicAbiBuilder { config, cx };
        let mut state = SymbolicAbiState::default();
        let bytes = (0..CREATE_CALLDATA_FALLBACK_LEN.min(max_len))
            .map(|idx| builder.fresh_byte(&mut state, &format!("{prefix}_fallback_{idx}")))
            .collect();
        let bytes = SymBytes::exprs(cx, bytes);
        let selector = bytes.right_aligned_word(cx, 0, 4);
        for function in abi.functions() {
            let selector = SymBoolExpr::eq_word_const(
                cx,
                &selector,
                U256::from_be_slice(function.selector().as_slice()),
            );
            state.constraints.push(selector.not(cx));
        }
        let fallback =
            Self { bytes, inputs: Vec::new(), constraints: state.constraints, size: None };

        let mut variants = vec![empty, fallback];
        for (idx, function) in abi.functions().enumerate() {
            if include_view
                || !matches!(
                    function.state_mutability,
                    StateMutability::Pure | StateMutability::View
                )
            {
                variants.extend(Self::variants_with_prefix(
                    function,
                    config,
                    cx,
                    &format!("{prefix}_{idx}"),
                )?);
            }
        }
        Ok(variants)
    }

    pub(super) fn call_data(&self, cx: &mut SymCx) -> SymCalldata {
        match &self.size {
            Some(size) => SymCalldata::with_size_word(self.bytes.clone(), size.clone()),
            None => SymCalldata::from_bytes(cx, self.bytes.clone()),
        }
    }

    /// Returns this calldata ABI-encoded as a single `bytes` value.
    pub(super) fn abi_encoded_bytes(&self, cx: &mut SymCx) -> SymBytes {
        let value = SymbolicAbiValue::Bytes {
            len: SymExpr::constant(cx, U256::from(self.bytes.len())),
            bytes: self.bytes.clone(),
        };
        encode_sequence(cx, [&value])
    }

    /// Returns symbolic calldata constraints.
    pub(super) fn constraints(&self) -> &[SymBoolExpr] {
        &self.constraints
    }

    /// Consumes this symbolic calldata into its constraints.
    pub(super) fn into_constraints(self) -> Vec<SymBoolExpr> {
        self.constraints
    }

    pub(super) fn model_to_args(
        &self,
        cx: &mut SymCx,
        model: &(impl SymbolicModelLookup + ?Sized),
    ) -> Result<Vec<DynSolValue>, SymbolicError> {
        self.inputs.iter().map(|input| input.value.model_value(cx, model)).collect()
    }

    /// Evaluates the full calldata bytes under a solver model.
    pub(super) fn model_to_bytes(
        &self,
        cx: &mut SymCx,
        model: &(impl SymbolicModelLookup + ?Sized),
    ) -> Result<Vec<u8>, SymbolicError> {
        let mut bytes = self.bytes.eval_model(cx, model)?;
        if let Some(size) = &self.size {
            let size = size.eval_model(model)?;
            bytes.truncate(usize::try_from(size).unwrap_or(usize::MAX));
        }
        Ok(bytes)
    }

    pub(super) fn seed_model(
        &self,
        cx: &mut SymCx,
        seed: &SymbolicConcreteInput,
    ) -> Option<SymbolicModel> {
        if seed.args.len() != self.inputs.len() {
            return None;
        }

        let mut model = SymbolicModel::default();
        for (input, arg) in self.inputs.iter().zip(&seed.args) {
            if !input.value.seed_model_value(cx, &mut model, arg) {
                return None;
            }
        }

        for constraint in &self.constraints {
            if constraint.eval_model_if_complete(&model).ok().flatten() != Some(true) {
                return None;
            }
        }

        let calldata = self.bytes.eval_model(cx, &model).ok()?;
        (calldata.as_slice() == seed.calldata.as_ref()).then_some(model)
    }
}

#[derive(Clone, Debug)]
pub(super) struct SymbolicInput {
    value: SymbolicAbiValue,
}

impl SymbolicInput {
    pub(super) fn variants<'a, 'cx>(
        builder: &mut SymbolicAbiBuilder<'a, 'cx>,
        state: SymbolicAbiState,
        prefix: &str,
        idx: usize,
        abi_name: Option<&str>,
        ty: &str,
    ) -> Result<Vec<(SymbolicAbiState, Self)>, SymbolicError> {
        let ty =
            DynSolType::parse(ty).map_err(|_| SymbolicError::UnsupportedAbi(ty.to_string()))?;
        let name = format!("{prefix}_{idx}");
        let abi_name = abi_name.filter(|name| !name.is_empty()).map(str::to_string);
        let path = AbiInputPath { halmos: abi_name.clone(), legacy: abi_name };
        builder.value_variants(state, name, path, &ty).map(|variants| {
            variants.into_iter().map(|(state, value)| (state, Self { value })).collect()
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct SymbolicAbiState {
    constraints: Vec<SymBoolExpr>,
    positional_dynamic_index: usize,
}

#[derive(Debug)]
pub(super) struct SymbolicAbiBuilder<'a, 'cx> {
    config: &'a SymbolicConfig,
    cx: &'cx mut SymCx,
}

impl<'a, 'cx> SymbolicAbiBuilder<'a, 'cx> {
    pub(super) fn value(
        &mut self,
        state: &mut SymbolicAbiState,
        name: String,
        ty: &DynSolType,
    ) -> Result<SymbolicAbiValue, SymbolicError> {
        Ok(match ty {
            DynSolType::Bool => {
                let word = self.fresh_word(&name);
                state.constraints.push(SymBoolExpr::cmp_word_const(
                    self.cx,
                    SymCmpOp::Ult,
                    &word,
                    U256::from(2),
                ));
                SymbolicAbiValue::Bool { word }
            }
            DynSolType::Uint(bits) => {
                let word = self.fresh_word(&name);
                self.constrain_uint(state, &word, *bits);
                SymbolicAbiValue::Uint { bits: *bits, word }
            }
            DynSolType::Int(bits) => {
                let word = self.fresh_word(&name);
                self.constrain_int(state, &word, *bits);
                SymbolicAbiValue::Int { bits: *bits, word }
            }
            DynSolType::FixedBytes(size) => {
                let bytes = (0..*size)
                    .map(|idx| self.fresh_byte(state, &format!("{name}_{idx}")))
                    .collect();
                SymbolicAbiValue::FixedBytes { bytes: SymBytes::exprs(self.cx, bytes), size: *size }
            }
            DynSolType::Address => {
                let word = self.fresh_word(&name);
                self.constrain_uint(state, &word, 160);
                SymbolicAbiValue::Address { word }
            }
            _ => return Err(SymbolicError::UnsupportedAbi(ty.to_string())),
        })
    }

    pub(super) fn value_variants(
        &mut self,
        state: SymbolicAbiState,
        name: String,
        path: AbiInputPath,
        ty: &DynSolType,
    ) -> Result<Vec<(SymbolicAbiState, SymbolicAbiValue)>, SymbolicError> {
        Ok(match ty {
            DynSolType::Bytes => {
                let mut state = state;
                let lengths =
                    self.next_dynamic_length_options(&mut state, &name, &path, DynamicKind::Bytes)?;
                let limit = calldata_variant_limit(self.config);
                let mut variants = Vec::new();
                for len in lengths {
                    let mut state = state.clone();
                    let bytes = (0..len as usize)
                        .map(|idx| self.fresh_byte(&mut state, &format!("{name}_{idx}")))
                        .collect();
                    let value = SymbolicAbiValue::Bytes {
                        len: SymExpr::constant(self.cx, U256::from(len)),
                        bytes: SymBytes::exprs(self.cx, bytes),
                    };
                    push_variant(&mut variants, (state, value), limit)?;
                }
                variants
            }
            DynSolType::String => {
                let mut state = state;
                let lengths = self.next_dynamic_length_options(
                    &mut state,
                    &name,
                    &path,
                    DynamicKind::String,
                )?;
                let limit = calldata_variant_limit(self.config);
                let mut variants = Vec::new();
                for len in lengths {
                    let mut state = state.clone();
                    let bytes = (0..len as usize)
                        .map(|idx| self.fresh_byte(&mut state, &format!("{name}_{idx}")))
                        .collect::<Vec<_>>();
                    state.constraints.extend(utf8_conditions(self.cx, &bytes, None));
                    let value = SymbolicAbiValue::String { bytes: SymBytes::exprs(self.cx, bytes) };
                    push_variant(&mut variants, (state, value), limit)?;
                }
                variants
            }
            DynSolType::Array(inner) => {
                let mut state = state;
                let lengths =
                    self.next_dynamic_length_options(&mut state, &name, &path, DynamicKind::Array)?;
                let limit = calldata_variant_limit(self.config);
                let mut variants = Vec::new();
                for len in lengths {
                    for (state, elements) in self.array_elements_variants(
                        state.clone(),
                        &name,
                        &path,
                        inner,
                        len as usize,
                    )? {
                        push_variant(
                            &mut variants,
                            (state, SymbolicAbiValue::Array { elements }),
                            limit,
                        )?;
                    }
                }
                variants
            }
            DynSolType::FixedArray(inner, len) => {
                self.array_elements_variants(state, &name, &path, inner, *len).map(|variants| {
                    variants
                        .into_iter()
                        .map(|(state, elements)| (state, SymbolicAbiValue::FixedArray { elements }))
                        .collect()
                })?
            }
            DynSolType::Tuple(types) => self
                .tuple_elements_variants(state, &name, &path, types)?
                .into_iter()
                .map(|(state, elements)| (state, SymbolicAbiValue::Tuple { elements }))
                .collect(),
            DynSolType::CustomStruct { tuple, .. } => self
                .tuple_elements_variants(state, &name, &path, tuple)?
                .into_iter()
                .map(|(state, elements)| (state, SymbolicAbiValue::Tuple { elements }))
                .collect(),
            _ => {
                let mut state = state;
                let value = self.value(&mut state, name, ty)?;
                vec![(state, value)]
            }
        })
    }

    pub(super) fn array_elements_variants(
        &mut self,
        state: SymbolicAbiState,
        name: &str,
        path: &AbiInputPath,
        inner: &DynSolType,
        len: usize,
    ) -> Result<Vec<(SymbolicAbiState, Vec<SymbolicAbiValue>)>, SymbolicError> {
        let limit = calldata_variant_limit(self.config);
        let mut variants = vec![(state, Vec::with_capacity(len))];
        for idx in 0..len {
            let mut next_variants = Vec::new();
            for (state, elements) in variants {
                for (state, value) in
                    self.value_variants(state, format!("{name}_{idx}"), path.element(idx), inner)?
                {
                    let mut elements = elements.clone();
                    elements.push(value);
                    push_variant(&mut next_variants, (state, elements), limit)?;
                }
            }
            variants = next_variants;
        }
        Ok(variants)
    }

    pub(super) fn tuple_elements_variants(
        &mut self,
        state: SymbolicAbiState,
        name: &str,
        path: &AbiInputPath,
        types: &[DynSolType],
    ) -> Result<Vec<(SymbolicAbiState, Vec<SymbolicAbiValue>)>, SymbolicError> {
        let limit = calldata_variant_limit(self.config);
        let mut variants = vec![(state, Vec::with_capacity(types.len()))];
        for (idx, ty) in types.iter().enumerate() {
            let mut next_variants = Vec::new();
            for (state, elements) in variants {
                for (state, value) in
                    self.value_variants(state, format!("{name}_{idx}"), path.member(idx), ty)?
                {
                    let mut elements = elements.clone();
                    elements.push(value);
                    push_variant(&mut next_variants, (state, elements), limit)?;
                }
            }
            variants = next_variants;
        }
        Ok(variants)
    }

    pub(super) fn fresh_word(&mut self, name: &str) -> SymExpr {
        let symbol = self.cx.intern(name);
        self.cx.mark_replayable_input(symbol);
        SymExpr::get_var(self.cx, symbol)
    }

    pub(super) fn fresh_byte(&mut self, state: &mut SymbolicAbiState, name: &str) -> SymExpr {
        let word = self.fresh_word(name);
        state.constraints.push(SymBoolExpr::cmp_word_const(
            self.cx,
            SymCmpOp::Ult,
            &word,
            U256::from(256),
        ));
        word
    }

    pub(super) fn next_dynamic_length_options(
        &self,
        state: &mut SymbolicAbiState,
        name: &str,
        path: &AbiInputPath,
        kind: DynamicKind,
    ) -> Result<Vec<u32>, SymbolicError> {
        // The Halmos path wins over the legacy one.
        let named_lengths = std::iter::once(name)
            .chain(path.halmos.as_deref())
            .chain(path.legacy.as_deref())
            .find_map(|name| self.config.dynamic_lengths.get(name));

        let lengths = if let Some(lengths) = named_lengths {
            lengths.clone()
        } else if let Some(lengths) = kind.default_lengths(self.config) {
            lengths.to_vec()
        } else if let Some(len) =
            self.config.array_lengths.get(state.positional_dynamic_index).copied()
        {
            state.positional_dynamic_index += 1;
            vec![len]
        } else {
            vec![self.config.default_dynamic_length]
        };

        if lengths.is_empty() {
            return Err(SymbolicError::UnsupportedAbi(
                "symbolic dynamic length set must not be empty".to_string(),
            ));
        }
        for len in &lengths {
            if *len > self.config.max_dynamic_length {
                return Err(SymbolicError::UnsupportedAbi(format!(
                    "symbolic {} length {len} exceeds max_dynamic_length {}",
                    kind.name(),
                    self.config.max_dynamic_length
                )));
            }
        }
        Ok(lengths)
    }

    pub(super) fn constrain_uint(
        &mut self,
        state: &mut SymbolicAbiState,
        word: &SymExpr,
        bits: usize,
    ) {
        if bits < 256 {
            state.constraints.push(SymBoolExpr::cmp_word_const(
                self.cx,
                SymCmpOp::Ult,
                word,
                U256::ONE << bits,
            ));
        }
    }

    pub(super) fn constrain_int(
        &mut self,
        state: &mut SymbolicAbiState,
        word: &SymExpr,
        bits: usize,
    ) {
        if bits < 256 {
            let byte_index = U256::from(bits / 8 - 1);
            let signextended = signextend_word(self.cx, byte_index, word.clone());
            state.constraints.push(SymBoolExpr::eq(self.cx, word.clone(), signextended));
        }
    }

    pub(super) fn encode_sequence<'v>(
        &mut self,
        values: impl IntoIterator<Item = &'v SymbolicAbiValue>,
    ) -> SymBytes {
        encode_sequence(self.cx, values)
    }
}

/// Validates that positional ABI length config can be consumed by at least one expanded variant.
fn validate_positional_dynamic_lengths(
    config: &SymbolicConfig,
    max_positional_dynamic_index: usize,
) -> Result<(), SymbolicError> {
    if config.array_lengths.len() > max_positional_dynamic_index {
        return Err(SymbolicError::UnsupportedAbi(format!(
            "symbolic.array_lengths has {} entries but ABI used at most {} positional dynamic leaves",
            config.array_lengths.len(),
            max_positional_dynamic_index
        )));
    }
    Ok(())
}

/// Enumerates address partitions within the variant budget, all-distinct first.
fn set_partitions(len: usize, limit: usize) -> Result<Vec<Vec<Vec<usize>>>, SymbolicError> {
    let mut out = Vec::new();
    let mut blocks = Vec::<Vec<usize>>::new();
    fn go(
        idx: usize,
        len: usize,
        blocks: &mut Vec<Vec<usize>>,
        out: &mut Vec<Vec<Vec<usize>>>,
        limit: usize,
    ) -> Result<(), SymbolicError> {
        if idx == len {
            return push_variant(out, blocks.clone(), limit);
        }
        blocks.push(vec![idx]);
        go(idx + 1, len, blocks, out, limit)?;
        blocks.pop();
        for block in 0..blocks.len() {
            blocks[block].push(idx);
            go(idx + 1, len, blocks, out, limit)?;
            blocks[block].pop();
        }
        Ok(())
    }
    go(0, len, &mut blocks, &mut out, limit)?;
    Ok(out)
}

/// Returns the maximum number of calldata variants allowed during ABI expansion.
fn calldata_variant_limit(config: &SymbolicConfig) -> usize {
    config.path_width().max(1) as usize
}

/// Adds one expansion variant while enforcing the configured symbolic path-width budget.
fn push_variant<T>(variants: &mut Vec<T>, variant: T, limit: usize) -> Result<(), SymbolicError> {
    if variants.len() >= limit {
        return Err(SymbolicError::CalldataVariantLimit(limit));
    }
    variants.push(variant);
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum DynamicKind {
    Array,
    Bytes,
    String,
}

impl DynamicKind {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Array => "array",
            Self::Bytes => "bytes",
            Self::String => "string",
        }
    }

    pub(super) fn default_lengths(self, config: &SymbolicConfig) -> Option<&[u32]> {
        match self {
            Self::Array if !config.default_array_lengths.is_empty() => {
                Some(&config.default_array_lengths)
            }
            Self::Bytes | Self::String if !config.default_bytes_lengths.is_empty() => {
                Some(&config.default_bytes_lengths)
            }
            _ => None,
        }
    }
}

/// The names a dynamic input's lengths can be keyed by, besides its generated name.
#[derive(Debug)]
pub(super) struct AbiInputPath {
    /// The Halmos path, such as `items[1]`.
    halmos: Option<String>,
    /// The legacy path, such as `items_1`.
    legacy: Option<String>,
}

impl AbiInputPath {
    /// Returns the paths of array element `idx`.
    fn element(&self, idx: usize) -> Self {
        Self {
            halmos: self.halmos.as_ref().map(|path| format!("{path}[{idx}]")),
            legacy: self.legacy.as_ref().map(|path| format!("{path}_{idx}")),
        }
    }

    /// Returns the paths of tuple member `idx`; Halmos names members by field name, which is not
    /// tracked here.
    fn member(&self, idx: usize) -> Self {
        Self { halmos: None, legacy: self.legacy.as_ref().map(|path| format!("{path}_{idx}")) }
    }
}

#[derive(Clone, Debug)]
pub(super) enum SymbolicAbiValue {
    Bool { word: SymExpr },
    Uint { bits: usize, word: SymExpr },
    Int { bits: usize, word: SymExpr },
    FixedBytes { bytes: SymBytes, size: usize },
    Address { word: SymExpr },
    Bytes { len: SymExpr, bytes: SymBytes },
    String { bytes: SymBytes },
    Array { elements: Vec<Self> },
    FixedArray { elements: Vec<Self> },
    Tuple { elements: Vec<Self> },
}

impl SymbolicAbiValue {
    /// Returns whether `is_dynamic` holds.
    pub(super) fn is_dynamic(&self) -> bool {
        match self {
            Self::Bool { .. }
            | Self::Uint { .. }
            | Self::Int { .. }
            | Self::FixedBytes { .. }
            | Self::Address { .. } => false,
            Self::Bytes { .. } | Self::String { .. } | Self::Array { .. } => true,
            Self::FixedArray { elements } | Self::Tuple { elements } => {
                elements.iter().any(Self::is_dynamic)
            }
        }
    }

    pub(super) fn head_size(&self) -> usize {
        if self.is_dynamic() {
            32
        } else {
            match self {
                Self::Bool { .. }
                | Self::Uint { .. }
                | Self::Int { .. }
                | Self::FixedBytes { .. }
                | Self::Address { .. } => 32,
                Self::FixedArray { elements } | Self::Tuple { elements } => {
                    elements.iter().map(Self::head_size).sum()
                }
                Self::Bytes { .. } | Self::String { .. } | Self::Array { .. } => 32,
            }
        }
    }

    pub(super) fn model_value(
        &self,
        cx: &mut SymCx,
        model: &(impl SymbolicModelLookup + ?Sized),
    ) -> Result<DynSolValue, SymbolicError> {
        Ok(match self {
            Self::Bool { word } => DynSolValue::Bool(!word.eval_model(model)?.is_zero()),
            Self::Uint { bits, word } => {
                DynSolValue::Uint(mask_bits(word.eval_model(model)?, *bits), *bits)
            }
            Self::Int { bits, word } => {
                DynSolValue::Int(I256::from_raw(word.eval_model(model)?), *bits)
            }
            Self::FixedBytes { bytes, size } => {
                let mut word = [0u8; 32];
                for (idx, out) in word.iter_mut().enumerate().take(bytes.len()) {
                    *out = bytes.byte(cx, idx).eval_model(model)?.to::<u8>();
                }
                DynSolValue::FixedBytes(B256::from(word), *size)
            }
            Self::Address { word } => {
                DynSolValue::Address(word_to_address(word.eval_model(model)?))
            }
            Self::Bytes { len, bytes } => {
                let len = len.eval_model(model)?;
                let len = usize::try_from(len)
                    .ok()
                    .filter(|len| *len <= bytes.len())
                    .ok_or_else(|| SymbolicError::Solver("invalid symbolic bytes length".into()))?;
                let mut bytes = bytes.eval_model(cx, model)?;
                bytes.truncate(len);
                DynSolValue::Bytes(bytes)
            }
            Self::String { bytes } => {
                let bytes = bytes.eval_model(cx, model)?;
                let value = String::from_utf8(bytes).map_err(|err| {
                    SymbolicError::Solver(format!("invalid symbolic string model: {err}"))
                })?;
                DynSolValue::String(value)
            }
            Self::Array { elements } => DynSolValue::Array(
                elements
                    .iter()
                    .map(|value| value.model_value(cx, model))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Self::FixedArray { elements } => DynSolValue::FixedArray(
                elements
                    .iter()
                    .map(|value| value.model_value(cx, model))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Self::Tuple { elements } => DynSolValue::Tuple(
                elements
                    .iter()
                    .map(|value| value.model_value(cx, model))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        })
    }

    pub(super) fn seed_model_value(
        &self,
        cx: &mut SymCx,
        model: &mut SymbolicModel,
        value: &DynSolValue,
    ) -> bool {
        match (self, value) {
            (Self::Bool { word }, DynSolValue::Bool(value)) => {
                word.assign_model_value(model, U256::from(*value as u8))
            }
            (Self::Uint { bits, word }, DynSolValue::Uint(value, value_bits))
                if bits == value_bits =>
            {
                word.assign_model_value(model, *value)
            }
            (Self::Int { bits, word }, DynSolValue::Int(value, value_bits))
                if bits == value_bits =>
            {
                word.assign_model_value(model, value.into_raw())
            }
            (Self::FixedBytes { bytes, size }, DynSolValue::FixedBytes(value, value_size))
                if size == value_size =>
            {
                seed_model_bytes(cx, model, bytes, &value.as_slice()[..*size])
            }
            (Self::Address { word }, DynSolValue::Address(value)) => {
                word.assign_model_value(model, address_word(*value))
            }
            (Self::Bytes { len, bytes }, DynSolValue::Bytes(value)) => {
                len.assign_model_value(model, U256::from(value.len()))
                    && seed_model_bytes(cx, model, bytes, value)
            }
            (Self::String { bytes }, DynSolValue::String(value)) => {
                seed_model_bytes(cx, model, bytes, value.as_bytes())
            }
            (Self::Array { elements }, DynSolValue::Array(values))
            | (Self::FixedArray { elements }, DynSolValue::FixedArray(values))
            | (Self::Tuple { elements }, DynSolValue::Tuple(values)) => {
                seed_model_elements(cx, model, elements, values)
            }
            (Self::Tuple { elements }, DynSolValue::CustomStruct { tuple, .. }) => {
                seed_model_elements(cx, model, elements, tuple)
            }
            _ => false,
        }
    }
}

fn seed_model_elements(
    cx: &mut SymCx,
    model: &mut SymbolicModel,
    elements: &[SymbolicAbiValue],
    values: &[DynSolValue],
) -> bool {
    elements.len() == values.len()
        && elements
            .iter()
            .zip(values)
            .all(|(element, value)| element.seed_model_value(cx, model, value))
}

fn seed_model_bytes(
    cx: &mut SymCx,
    model: &mut SymbolicModel,
    bytes: &SymBytes,
    value: &[u8],
) -> bool {
    bytes.len() == value.len()
        && value
            .iter()
            .enumerate()
            .all(|(idx, byte)| bytes.byte(cx, idx).assign_model_value(model, U256::from(*byte)))
}

pub(super) fn encode_sequence<'a>(
    cx: &mut SymCx,
    values: impl IntoIterator<Item = &'a SymbolicAbiValue>,
) -> SymBytes {
    let values = values.into_iter().collect::<Vec<_>>();
    let head_size = values.iter().map(|value| value.head_size()).sum::<usize>();
    let mut head = Vec::with_capacity(values.len());
    let mut tail = Vec::new();
    let mut tail_len = 0usize;

    for value in values {
        if value.is_dynamic() {
            let offset = SymExpr::constant(cx, U256::from(head_size + tail_len));
            head.push(offset.into_bytes(cx));
            let body = encode_dynamic_body(cx, value);
            tail_len += body.len();
            tail.push(body);
        } else {
            head.push(encode_static(cx, value));
        }
    }

    SymBytes::concat(cx, head.into_iter().chain(tail))
}

fn encode_static(cx: &mut SymCx, value: &SymbolicAbiValue) -> SymBytes {
    match value {
        SymbolicAbiValue::Bool { word }
        | SymbolicAbiValue::Uint { word, .. }
        | SymbolicAbiValue::Int { word, .. }
        | SymbolicAbiValue::Address { word } => word.clone().into_bytes(cx),
        SymbolicAbiValue::FixedBytes { bytes, .. } => {
            let padding = SymBytes::concrete(cx, vec![0; 32usize.saturating_sub(bytes.len())]);
            SymBytes::concat(cx, [bytes.clone(), padding])
        }
        SymbolicAbiValue::FixedArray { elements } | SymbolicAbiValue::Tuple { elements } => {
            encode_sequence(cx, elements.iter())
        }
        SymbolicAbiValue::Bytes { .. }
        | SymbolicAbiValue::String { .. }
        | SymbolicAbiValue::Array { .. } => unreachable!("dynamic ABI value encoded as static"),
    }
}

fn encode_dynamic_body(cx: &mut SymCx, value: &SymbolicAbiValue) -> SymBytes {
    match value {
        SymbolicAbiValue::Bytes { len, bytes } => {
            encode_packed_bytes_with_len(cx, len.clone(), bytes)
        }
        SymbolicAbiValue::String { bytes } => {
            let len = SymExpr::constant(cx, U256::from(bytes.len()));
            encode_packed_bytes_with_len(cx, len, bytes)
        }
        SymbolicAbiValue::Array { elements } => {
            let len = SymExpr::constant(cx, U256::from(elements.len()));
            let len = len.into_bytes(cx);
            let elements = encode_sequence(cx, elements.iter());
            SymBytes::concat(cx, [len, elements])
        }
        SymbolicAbiValue::FixedArray { elements } | SymbolicAbiValue::Tuple { elements } => {
            encode_sequence(cx, elements.iter())
        }
        SymbolicAbiValue::Bool { .. }
        | SymbolicAbiValue::Uint { .. }
        | SymbolicAbiValue::Int { .. }
        | SymbolicAbiValue::FixedBytes { .. }
        | SymbolicAbiValue::Address { .. } => unreachable!("static ABI value encoded as dynamic"),
    }
}

pub(super) fn encode_packed_bytes_with_len(
    cx: &mut SymCx,
    len: SymExpr,
    bytes: &SymBytes,
) -> SymBytes {
    let padded_len = bytes.len().next_multiple_of(32);
    let len = len.into_bytes(cx);
    let padding = SymBytes::concrete(cx, vec![0; padded_len - bytes.len()]);
    SymBytes::concat(cx, [len, bytes.clone(), padding])
}

/// Returns the conditions under which `bytes` are well-formed UTF-8, the strings Forge
/// generates, replays, and decodes as revert messages. With `total`, only the first `total` bytes
/// must be well-formed.
pub(crate) fn utf8_conditions(
    cx: &mut SymCx,
    bytes: &[SymExpr],
    total: Option<&SymExpr>,
) -> Vec<SymBoolExpr> {
    let ge = |cx: &mut SymCx, byte: &SymExpr, value: u8| {
        SymBoolExpr::cmp_word_const(cx, SymCmpOp::Uge, byte, U256::from(value))
    };
    let le = |cx: &mut SymCx, byte: &SymExpr, value: u8| {
        SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, byte, U256::from(value))
    };
    let range = |cx: &mut SymCx, byte: &SymExpr, low: u8, high: u8| {
        let low = ge(cx, byte, low);
        let high = le(cx, byte, high);
        SymBoolExpr::and(cx, vec![low, high])
    };
    // Lead bytes of 2, 3, and 4 byte sequences.
    let leads = [(2, 0xc2, 0xdf), (3, 0xe0, 0xef), (4, 0xf0, 0xf4)];
    let mut valid = Vec::with_capacity(bytes.len());
    for (idx, byte) in bytes.iter().enumerate() {
        let mut cases = vec![range(cx, byte, 0x00, 0x7f)];

        // A continuation byte must belong to the sequence of a lead byte before it.
        let mut owners = Vec::new();
        for (len, low, high) in leads {
            for back in (1..len).filter(|back| *back <= idx) {
                owners.push(range(cx, &bytes[idx - back], low, high));
            }
        }
        let owner = SymBoolExpr::or(cx, owners);
        let continuation = range(cx, byte, 0x80, 0xbf);
        cases.push(SymBoolExpr::and(cx, vec![continuation, owner]));

        // A lead byte must be followed by its continuation bytes, without overlong encodings,
        // surrogates, or code points above U+10FFFF.
        for (len, low, high) in leads.into_iter().filter(|(len, ..)| idx + len <= bytes.len()) {
            let mut conditions = vec![range(cx, byte, low, high)];
            conditions.extend((1..len).map(|next| range(cx, &bytes[idx + next], 0x80, 0xbf)));
            if let Some(total) = total {
                conditions.push(SymBoolExpr::cmp_word_const(
                    cx,
                    SymCmpOp::Uge,
                    total,
                    U256::from(idx + len),
                ));
            }
            let next = &bytes[idx + 1];
            match len {
                3 => {
                    // `E0` needs `A0..=BF` next, and `ED` needs `80..=9F` next.
                    let not_e0 = ge(cx, byte, 0xe1);
                    let next_high = ge(cx, next, 0xa0);
                    conditions.push(SymBoolExpr::or(cx, vec![not_e0, next_high]));
                    let below_ed = le(cx, byte, 0xec);
                    let above_ed = ge(cx, byte, 0xee);
                    let next_low = le(cx, next, 0x9f);
                    conditions.push(SymBoolExpr::or(cx, vec![below_ed, above_ed, next_low]));
                }
                4 => {
                    // `F0` needs `90..=BF` next, and `F4` needs `80..=8F` next.
                    let not_f0 = ge(cx, byte, 0xf1);
                    let next_high = ge(cx, next, 0x90);
                    conditions.push(SymBoolExpr::or(cx, vec![not_f0, next_high]));
                    let not_f4 = le(cx, byte, 0xf3);
                    let next_low = le(cx, next, 0x8f);
                    conditions.push(SymBoolExpr::or(cx, vec![not_f4, next_low]));
                }
                _ => {}
            }
            cases.push(SymBoolExpr::and(cx, conditions));
        }
        if let Some(total) = total {
            cases.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, total, U256::from(idx)));
        }
        valid.push(SymBoolExpr::or(cx, cases));
    }
    valid
}
