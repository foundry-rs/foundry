use super::{runtime::*, *};

#[derive(Clone, Debug)]
pub(super) struct SymbolicCalldata {
    bytes: SymBytes,
    inputs: Vec<SymbolicAbiValue>,
    constraints: Vec<SymBoolExpr>,
    /// Symbolic length of the calldata, at most `bytes.len()`, when it is not fixed.
    size: Option<SymExpr>,
}

impl SymbolicCalldata {
    /// Builds calldata of `bytes` with no ABI inputs.
    const fn unstructured(
        bytes: SymBytes,
        constraints: Vec<SymBoolExpr>,
        size: Option<SymExpr>,
    ) -> Self {
        Self { bytes, inputs: Vec::new(), constraints, size }
    }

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
        Ok(Self::unstructured(
            SymBytes::concrete(cx, function.selector().to_vec()),
            Vec::new(),
            None,
        ))
    }

    /// Builds `len` bytes of unconstrained raw calldata that is not tied to any ABI.
    pub(super) fn raw(cx: &mut SymCx, len: usize, prefix: &str) -> Self {
        let bytes = Self::raw_bytes(cx, len, prefix, len % 32 == 4);
        Self::unstructured(bytes, Vec::new(), None)
    }

    /// Builds `len` unconstrained bytes from one symbol per word, so that loading a word gives its
    /// symbol. The words start after the four bytes of a selector if there is a `selector`.
    fn raw_bytes(cx: &mut SymCx, len: usize, prefix: &str, selector: bool) -> SymBytes {
        let mut parts = Vec::new();
        let words_len = if selector {
            let word = SymExpr::replayable_input(cx, &format!("{prefix}_raw{len}_selector"));
            parts.push(SymBytes::word(cx, word).slice_concrete(cx, 28, 4));
            len.saturating_sub(4)
        } else {
            len
        };
        parts.extend((0..words_len.div_ceil(32)).map(|idx| {
            let word = SymExpr::replayable_input(cx, &format!("{prefix}_raw{len}_{idx}"));
            SymBytes::word(cx, word)
        }));
        SymBytes::concat(cx, parts).slice_concrete(cx, 0, len)
    }

    /// Builds unconstrained raw calldata of a symbolic length of at most `max` bytes, whose
    /// bytes past its end read as zero.
    pub(super) fn symbolic_size(cx: &mut SymCx, max: usize, prefix: &str) -> Self {
        let bytes = Self::raw_bytes(cx, max, prefix, true);
        let size = SymExpr::var(cx, &format!("{prefix}_size"));
        let fits = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &size, U256::from(max));
        let bytes = SymBytes::sized(cx, bytes, size.clone(), max);
        Self::unstructured(bytes, vec![fits], Some(size))
    }

    pub(super) fn variants_with_prefix(
        function: &Function,
        config: &SymbolicConfig,
        cx: &mut SymCx,
        prefix: &str,
    ) -> Result<Vec<Self>, SymbolicError> {
        let mut builder = SymbolicAbiBuilder { config, cx };
        let variants = builder.elements_variants(
            SymbolicAbiState::default(),
            function.inputs.iter().enumerate().map(|(idx, input)| {
                let ty = input.resolve().map_err(|_| {
                    SymbolicError::UnsupportedAbi(input.selector_type().into_owned())
                })?;
                let path = AbiInputPath {
                    halmos: Some(input.name.clone()),
                    legacy: Some(input.name.clone()).filter(|name| !name.is_empty()),
                };
                Ok((format!("{prefix}_{idx}"), path, ty))
            }),
        )?;

        // Positional ABI length config must be consumed by at least one expanded variant.
        let max_positional_dynamic_index =
            variants.iter().map(|(state, _)| state.positional_dynamic_index).max().unwrap_or(0);
        if config.array_lengths.len() > max_positional_dynamic_index {
            return Err(SymbolicError::UnsupportedAbi(format!(
                "symbolic.array_lengths has {} entries but ABI used at most {} positional dynamic leaves",
                config.array_lengths.len(),
                max_positional_dynamic_index
            )));
        }

        variants
            .into_iter()
            .map(|(state, inputs)| {
                let selector = SymBytes::concrete(builder.cx, function.selector().to_vec());
                let encoded = encode_sequence(builder.cx, &inputs);
                let bytes = SymBytes::concat(builder.cx, [selector, encoded]);
                if bytes.len() > config.max_calldata_bytes as usize {
                    return Err(SymbolicError::Unsupported(
                        "symbolic calldata size exceeds configured max",
                    ));
                }
                Ok(Self { bytes, inputs, constraints: state.constraints, size: None })
            })
            .collect()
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
        let empty = Self::unstructured(SymBytes::empty(cx), Vec::new(), None);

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
        let fallback = Self::unstructured(bytes, state.constraints, None);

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
        self.inputs.iter().map(|input| input.model_value(cx, model)).collect()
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
        let seeded = self
            .inputs
            .iter()
            .zip(&seed.args)
            .all(|(input, arg)| input.seed_model_value(cx, &mut model, arg))
            && self.constraints.iter().all(|constraint| {
                constraint.eval_model_if_complete(&model).ok().flatten() == Some(true)
            });
        if !seeded {
            return None;
        }

        let calldata = self.bytes.eval_model(cx, &model).ok()?;
        (calldata.as_slice() == seed.calldata.as_ref()).then_some(model)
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
                self.constrain_uint(state, &word, 1);
                SymbolicAbiValue::Bool { word }
            }
            DynSolType::Uint(bits) => {
                let word = self.fresh_word(&name);
                self.constrain_uint(state, &word, *bits);
                SymbolicAbiValue::Uint { bits: *bits, word }
            }
            DynSolType::Int(bits) => {
                let word = self.fresh_word(&name);
                if *bits < 256 {
                    let byte_index = U256::from(bits / 8 - 1);
                    let signextended = signextend_word(self.cx, byte_index, word.clone());
                    state.constraints.push(SymBoolExpr::eq(self.cx, word.clone(), signextended));
                }
                SymbolicAbiValue::Int { bits: *bits, word }
            }
            DynSolType::FixedBytes(size) => {
                // One symbol as for the `uintN` of the same size. A symbol per byte would put 32
                // range conjuncts on the path and hide the word from every rule and the solver.
                let word = self.fresh_word(&name);
                self.constrain_uint(state, &word, size * 8);
                SymbolicAbiValue::FixedBytes { size: *size, word }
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
        mut state: SymbolicAbiState,
        name: String,
        path: AbiInputPath,
        ty: &DynSolType,
    ) -> Result<Vec<(SymbolicAbiState, SymbolicAbiValue)>, SymbolicError> {
        let limit = calldata_variant_limit(self.config);
        let mut variants = Vec::new();
        match ty {
            DynSolType::Bytes | DynSolType::String => {
                let is_string = matches!(ty, DynSolType::String);
                let kind = if is_string { DynamicKind::String } else { DynamicKind::Bytes };
                for len in self.next_dynamic_length_options(&mut state, &name, &path, kind)? {
                    let mut state = state.clone();
                    let bytes = (0..len as usize)
                        .map(|idx| self.fresh_byte(&mut state, &format!("{name}_{idx}")))
                        .collect::<Vec<_>>();
                    let value = if is_string {
                        state.constraints.extend(utf8_conditions(self.cx, &bytes, None));
                        SymbolicAbiValue::String { bytes: SymBytes::exprs(self.cx, bytes) }
                    } else {
                        SymbolicAbiValue::Bytes {
                            len: SymExpr::constant(self.cx, U256::from(len)),
                            bytes: SymBytes::exprs(self.cx, bytes),
                        }
                    };
                    push_variant(&mut variants, (state, value), limit)?;
                }
            }
            DynSolType::Array(inner) => {
                let lengths =
                    self.next_dynamic_length_options(&mut state, &name, &path, DynamicKind::Array)?;
                for len in lengths {
                    let elements = (0..len as usize)
                        .map(|idx| Ok((format!("{name}_{idx}"), path.element(idx), &**inner)));
                    for (state, elements) in self.elements_variants(state.clone(), elements)? {
                        push_variant(
                            &mut variants,
                            (state, SymbolicAbiValue::Array { elements }),
                            limit,
                        )?;
                    }
                }
            }
            DynSolType::FixedArray(inner, len) => {
                let elements =
                    (0..*len).map(|idx| Ok((format!("{name}_{idx}"), path.element(idx), &**inner)));
                return Ok(self
                    .elements_variants(state, elements)?
                    .into_iter()
                    .map(|(state, elements)| (state, SymbolicAbiValue::FixedArray { elements }))
                    .collect());
            }
            DynSolType::Tuple(types) | DynSolType::CustomStruct { tuple: types, .. } => {
                let fields = match ty {
                    DynSolType::CustomStruct { prop_names, .. } => prop_names.as_slice(),
                    _ => &[],
                };
                let elements = types.iter().enumerate().map(|(idx, ty)| {
                    Ok((format!("{name}_{idx}"), path.member(idx, fields.get(idx)), ty))
                });
                return Ok(self
                    .elements_variants(state, elements)?
                    .into_iter()
                    .map(|(state, elements)| (state, SymbolicAbiValue::Tuple { elements }))
                    .collect());
            }
            _ => {
                let value = self.value(&mut state, name, ty)?;
                variants.push((state, value));
            }
        }
        Ok(variants)
    }

    /// Expands the variants of a sequence of values, each named, keyed, and typed by an item of
    /// `items`.
    fn elements_variants<T: std::borrow::Borrow<DynSolType>>(
        &mut self,
        state: SymbolicAbiState,
        items: impl IntoIterator<Item = Result<(String, AbiInputPath, T), SymbolicError>>,
    ) -> Result<Vec<(SymbolicAbiState, Vec<SymbolicAbiValue>)>, SymbolicError> {
        let limit = calldata_variant_limit(self.config);
        let mut variants = vec![(state, Vec::new())];
        for item in items {
            let (name, path, ty) = item?;
            let mut next_variants = Vec::new();
            for (state, elements) in variants {
                for (state, value) in
                    self.value_variants(state, name.clone(), path.clone(), ty.borrow())?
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
        SymExpr::replayable_input(self.cx, name)
    }

    pub(super) fn fresh_byte(&mut self, state: &mut SymbolicAbiState, name: &str) -> SymExpr {
        let word = self.fresh_word(name);
        self.constrain_uint(state, &word, 8);
        word
    }

    pub(super) fn next_dynamic_length_options(
        &mut self,
        state: &mut SymbolicAbiState,
        name: &str,
        path: &AbiInputPath,
        kind: DynamicKind,
    ) -> Result<Vec<u32>, SymbolicError> {
        // The Halmos path wins over the legacy one.
        let named_lengths = std::iter::once(name)
            .chain(path.halmos.as_deref().filter(|path| !path.is_empty()))
            .chain(path.legacy.as_deref())
            .find_map(|name| self.config.dynamic_lengths.get_key_value(name));

        let lengths = if let Some((key, lengths)) = named_lengths {
            self.cx.mark_used_length_key(key);
            lengths.clone()
        } else if let Some(lengths) = kind.default_lengths(self.config) {
            lengths.to_vec()
        } else if let Some(len) =
            self.config.array_lengths.get(state.positional_dynamic_index).copied()
        {
            state.positional_dynamic_index += 1;
            vec![len]
        } else {
            self.cx.used_default_length = true;
            vec![self.config.default_dynamic_length]
        };

        if lengths.is_empty() {
            return Err(SymbolicError::UnsupportedAbi(
                "symbolic dynamic length set must not be empty".to_string(),
            ));
        }
        if let Some(len) = lengths.iter().find(|len| **len > self.config.max_dynamic_length) {
            return Err(SymbolicError::UnsupportedAbi(format!(
                "symbolic {} length {len} exceeds max_dynamic_length {}",
                kind.name(),
                self.config.max_dynamic_length
            )));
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
#[derive(Clone, Debug)]
pub(super) struct AbiInputPath {
    /// The Halmos path, such as `items[1]` or `order.data`. It is empty for an input without a
    /// name.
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

    /// Returns the paths of tuple member `idx`, whose Halmos path needs the name of the `field`.
    fn member(&self, idx: usize, field: Option<&String>) -> Self {
        let halmos = self.halmos.as_ref().zip(field).map(|(path, field)| {
            if path.is_empty() { field.clone() } else { format!("{path}.{field}") }
        });
        Self { halmos, legacy: self.legacy.as_ref().map(|path| format!("{path}_{idx}")) }
    }
}

#[derive(Clone, Debug)]
pub(super) enum SymbolicAbiValue {
    Bool { word: SymExpr },
    Uint { bits: usize, word: SymExpr },
    Int { bits: usize, word: SymExpr },
    FixedBytes { size: usize, word: SymExpr },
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
        match self {
            Self::FixedArray { elements } | Self::Tuple { elements } if !self.is_dynamic() => {
                elements.iter().map(Self::head_size).sum()
            }
            _ => 32,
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
            Self::FixedBytes { size, word } => {
                let word = word.eval_model(model)? << (256 - size * 8);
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
            Self::Array { elements } | Self::FixedArray { elements } | Self::Tuple { elements } => {
                let values = elements
                    .iter()
                    .map(|value| value.model_value(cx, model))
                    .collect::<Result<Vec<_>, _>>()?;
                match self {
                    Self::Array { .. } => DynSolValue::Array(values),
                    Self::FixedArray { .. } => DynSolValue::FixedArray(values),
                    _ => DynSolValue::Tuple(values),
                }
            }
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
            (Self::FixedBytes { size, word }, DynSolValue::FixedBytes(value, value_size))
                if size == value_size =>
            {
                word.assign_model_value(model, U256::from_be_bytes(value.0) >> (256 - size * 8))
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
            let body = encode_value(cx, value);
            tail_len += body.len();
            tail.push(body);
        } else {
            head.push(encode_value(cx, value));
        }
    }

    SymBytes::concat(cx, head.into_iter().chain(tail))
}

/// Encodes a static value in place, or the tail body of a dynamic value.
fn encode_value(cx: &mut SymCx, value: &SymbolicAbiValue) -> SymBytes {
    match value {
        SymbolicAbiValue::Bool { word }
        | SymbolicAbiValue::Uint { word, .. }
        | SymbolicAbiValue::Int { word, .. }
        | SymbolicAbiValue::Address { word } => word.clone().into_bytes(cx),
        SymbolicAbiValue::FixedBytes { size, word } => {
            // Fixed bytes are left-aligned.
            let shift = SymExpr::constant(cx, U256::from(256 - size * 8));
            SymExpr::binop(cx, SymBinOp::Shl, word.clone(), shift).into_bytes(cx)
        }
        SymbolicAbiValue::Bytes { len, bytes } => {
            encode_packed_bytes_with_len(cx, len.clone(), bytes)
        }
        SymbolicAbiValue::String { bytes } => {
            let len = SymExpr::constant(cx, U256::from(bytes.len()));
            encode_packed_bytes_with_len(cx, len, bytes)
        }
        SymbolicAbiValue::Array { elements } => {
            let len = SymExpr::constant(cx, U256::from(elements.len())).into_bytes(cx);
            let elements = encode_sequence(cx, elements);
            SymBytes::concat(cx, [len, elements])
        }
        SymbolicAbiValue::FixedArray { elements } | SymbolicAbiValue::Tuple { elements } => {
            encode_sequence(cx, elements)
        }
    }
}

fn encode_packed_bytes_with_len(cx: &mut SymCx, len: SymExpr, bytes: &SymBytes) -> SymBytes {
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
