use super::*;
use evm2::interpreter::gas::CALL_STIPEND;

/// Order of the secp256k1 curve, the exclusive bound of a valid signature scalar.
pub(crate) const SECP256K1_ORDER: U256 =
    U256::from_be_bytes(hex!("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141"));

/// Modulus of the BN254 base field, the exclusive bound of a valid point coordinate.
const BN254_FIELD_MODULUS: U256 =
    U256::from_be_bytes(hex!("30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47"));

/// Address of `P256VERIFY`, which Osaka adds and BSC has before it.
pub(crate) const P256VERIFY_ADDRESS: Address =
    address!("0x0000000000000000000000000000000000000100");

/// Returns the number of the Ethereum precompile at `address`, except for `P256VERIFY`.
pub(crate) fn precompile_number(address: Address) -> Option<u8> {
    let (zeros, number) = address.as_slice().split_at(PRECOMPILE_ADDRESS_LEADING_ZEROS);
    match number[0] {
        number @ 1..=17 if zeros.iter().all(|byte| *byte == 0) => Some(number),
        _ => None,
    }
}

/// Returns whether `address` is a precompile of Ethereum, on any hardfork. These read nothing but
/// their input, unlike those other networks add.
pub(crate) fn is_ethereum_precompile(address: Address) -> bool {
    <Precompiles>::base(SpecId::NEXT).as_map().contains(&address)
}

/// Returns the most gas a `gasleft()` call gives a precompile in a transaction with `gas_limit`
/// gas: 63/64 of the gas left (EIP-150), plus the value transfer stipend when it sends value.
pub(crate) fn precompile_call_gas(gas_limit: u64, sends_value: bool) -> u64 {
    let forwarded = gas_limit - gas_limit / 64;
    if sends_value { forwarded.saturating_add(CALL_STIPEND.into()) } else { forwarded }
}

/// Executes an Ethereum precompile as the configured network does, on concrete input with at most
/// `gas` gas.
///
/// Returns `None` when the precompile fails, including when it runs out of gas.
pub(crate) fn execute_precompile(
    cx: &mut SymCx,
    executor: &ExecutorView<'_>,
    address: Address,
    input: &[u8],
    gas: u64,
) -> Option<SymReturnData> {
    let output = executor.precompiles.run(address, input, gas)?;
    Some(SymReturnData::from_concrete_bytes(cx, output.into()))
}

pub(crate) fn execute_symbolic_precompile(
    cx: &mut SymCx,
    executor: &ExecutorView<'_>,
    address: Address,
    input: SymBytes,
    input_len: SymExpr,
    gas: u64,
) -> Result<Option<SymReturnData>, SymbolicError> {
    match precompile_number(address) {
        Some(1) => {
            // ECRECOVER ignores trailing bytes and pads short input with zeros.
            let input = SymBytes::sized(cx, input, input_len, 128);
            if let Ok(input) = input.concrete_bytes(cx, "symbolic ecrecover input") {
                return Ok(execute_precompile(cx, executor, address, &input, gas));
            }
            let signer = match symbolic_signer(cx, &input)? {
                Some((signed, signer)) => {
                    let signer = SymExpr::constant(cx, address_word(signer));
                    if signed.as_const() == Some(true) {
                        return Ok(Some(SymReturnData::from_words(cx, vec![signer])));
                    }
                    Some((signed, signer))
                }
                None => None,
            };
            let valid_v = ecrecover_signature_well_formed(cx, &input);
            if valid_v.as_const() == Some(false) {
                return Ok(Some(SymReturnData::empty(cx)));
            }

            let input = input.materialize(cx);
            let input_len = SymExpr::constant(cx, U256::from(128));
            let mut word = symbolic_hash_word_with_len(cx, "ecrecover", input, input_len);
            // Recovery may fail even with a valid v. Use an otherwise discarded byte of the
            // opaque word so this choice is independent of the low 160-bit recovered address.
            let recovered = byte_word(cx, U256::ZERO, word.clone()).nonzero_bool(cx);
            let recovered = SymBoolExpr::and(cx, vec![valid_v, recovered]);
            let full_len = SymExpr::constant(cx, U256::from(32));
            let empty_len = SymExpr::zero(cx);
            let mut len = SymExpr::ite(cx, recovered, full_len.clone(), empty_len);
            if let Some((signed, signer)) = signer {
                len = SymExpr::ite(cx, signed.clone(), full_len, len);
                word = SymExpr::ite(cx, signed, signer, word);
            }
            let bytes = address_bytes(cx, &word);
            let bytes = SymBytes::exprs(cx, bytes);
            Ok(Some(SymReturnData { len_word: len, bytes }))
        }
        Some(2) => {
            let input = input.materialize(cx);
            let word = symbolic_hash_word_with_len(cx, "sha256", input, input_len);
            let bytes = word.into_byte_exprs(cx);
            Ok(Some(SymReturnData::from_byte_exprs(cx, bytes)))
        }
        Some(3) => {
            let input = input.materialize(cx);
            let word = symbolic_hash_word_with_len(cx, "ripemd160", input, input_len);
            let bytes = address_bytes(cx, &word);
            Ok(Some(SymReturnData::from_byte_exprs(cx, bytes)))
        }
        Some(4) => Ok(Some(SymReturnData { len_word: input_len, bytes: input })),
        Some(5) => symbolic_modexp_precompile(cx, executor, &input, input_len, gas),
        Some(6..=8) => {
            Err(SymbolicError::Unsupported("BN254 handled by execute_bn254_precompile_call"))
        }
        Some(9) => {
            let input_len = input_len.as_usize_or("symbolic precompile input")?;
            if input_len != 213 {
                return Ok(None);
            }
            if input_len > input.len() {
                return Err(SymbolicError::Unsupported("out-of-bounds symbolic precompile input"));
            }
            // BLAKE2f costs one gas per round, from the first four input bytes.
            let (min_rounds, max_rounds) = symbolic_input_word_range(cx, &input, input_len, 0, 4);
            let (min_gas, max_gas) = (min_rounds.saturating_to(), max_rounds.saturating_to());
            if !precompile_gas_fits(gas, min_gas, max_gas, "symbolic blake2f precompile gas")? {
                return Ok(None);
            }
            let flag = input.byte(cx, 212);
            match flag.as_const() {
                Some(flag) if flag.is_zero() || flag == U256::ONE => {}
                Some(_) => return Ok(None),
                None => {
                    return Err(SymbolicError::Unsupported(
                        "symbolic blake2f precompile final flag not modeled",
                    ));
                }
            }
            Ok(Some(symbolic_fixed_len_precompile_output(cx, "blake2f", &input, input_len, 64)))
        }
        Some(10) => Err(SymbolicError::Unsupported("KZG handled by execute_kzg_precompile_call")),
        Some(11..=17) => {
            let input_len = input_len.as_usize_or("symbolic precompile input")?;
            if input_len > input.len() {
                return Err(SymbolicError::Unsupported("out-of-bounds symbolic precompile input"));
            }
            // The BLS12-381 precompiles charge for the length alone and accept zeros of any valid
            // length. If zeros fail, every other input of this length does as well.
            if execute_precompile(cx, executor, address, &vec![0; input_len], gas).is_none() {
                return Ok(None);
            }
            Err(SymbolicError::Unsupported("symbolic precompile input"))
        }
        None if address == P256VERIFY_ADDRESS => {
            let input_len = input_len.as_usize_or("symbolic precompile input")?;
            if input_len != 160 {
                return Ok(Some(SymReturnData::empty(cx)));
            }
            if input_len > input.len() {
                return Err(SymbolicError::Unsupported("out-of-bounds symbolic precompile input"));
            }
            // Whether the signature is valid is an opaque function of the input. An invalid one
            // returns no data.
            let opaque =
                symbolic_fixed_len_precompile_output(cx, "p256verify", &input, input_len, 32).bytes;
            let valid = opaque.word_at(cx, 0).nonzero_bool(cx);
            let full_len = SymExpr::constant(cx, U256::from(32));
            let empty_len = SymExpr::zero(cx);
            let len = SymExpr::ite(cx, valid, full_len, empty_len);
            let one = SymExpr::constant(cx, U256::ONE);
            let bytes = SymBytes::word(cx, one);
            Ok(Some(SymReturnData { len_word: len, bytes }))
        }
        _ => {
            let input_len = input_len.as_usize_or("symbolic precompile input")?;
            if input_len > input.len() {
                return Err(SymbolicError::Unsupported("out-of-bounds symbolic precompile input"));
            }
            let input = input
                .slice_concrete(cx, 0, input_len)
                .concrete_bytes(cx, "symbolic precompile input")?;
            Ok(execute_precompile(cx, executor, address, &input, gas))
        }
    }
}

/// Returns whether a 128-byte ECRECOVER input is a well-formed signature: `v` is 27 or 28 and `r`
/// and `s` are in `[1, n)`. The precompile returns no data otherwise.
pub(crate) fn ecrecover_signature_well_formed(cx: &mut SymCx, input: &SymBytes) -> SymBoolExpr {
    let v = input.word_at(cx, 32);
    let v27 = SymBoolExpr::eq_word_const(cx, &v, U256::from(27));
    let v28 = SymBoolExpr::eq_word_const(cx, &v, U256::from(28));
    let mut valid = vec![SymBoolExpr::or(cx, vec![v27, v28])];
    for offset in [64, 96] {
        let scalar = input.word_at(cx, offset);
        valid.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &scalar, SECP256K1_ORDER));
        valid.push(scalar.nonzero_bool(cx));
    }
    SymBoolExpr::and(cx, valid)
}

/// Opaque model of a BN254 precompile call on symbolic input.
pub(crate) struct SymbolicBn254Call {
    /// Whether every coordinate in the input is a field element. The call fails otherwise.
    pub(crate) in_field: SymBoolExpr,
    /// Whether the call succeeds, which also needs every point to be on its curve.
    pub(crate) succeeds: SymBoolExpr,
    /// What a successful call returns.
    pub(crate) output: SymReturnData,
}

/// Returns the model of the BN254 precompile `number`, or `None` when the call fails for every
/// input of this length.
pub(crate) fn symbolic_bn254_precompile(
    cx: &mut SymCx,
    number: u8,
    input: SymBytes,
    input_len: SymExpr,
) -> Result<Option<SymbolicBn254Call>, SymbolicError> {
    // Addition and multiplication ignore trailing bytes and pad short input with zeros.
    let (algorithm, input, coordinates_len) = match number {
        6 => ("bn254_add", SymBytes::sized(cx, input, input_len, 128), 128),
        7 => ("bn254_mul", SymBytes::sized(cx, input, input_len, 96), 64),
        _ => {
            let input_len = input_len.as_usize_or("symbolic precompile input")?;
            if input_len % 192 != 0 {
                return Ok(None);
            }
            if input_len > input.len() {
                return Err(SymbolicError::Unsupported("out-of-bounds symbolic precompile input"));
            }
            ("bn254_pairing", input, input_len)
        }
    };
    let in_field = (0..coordinates_len)
        .step_by(32)
        .map(|offset| {
            let coordinate = input.word_at(cx, offset);
            SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &coordinate, BN254_FIELD_MODULUS)
        })
        .collect();
    let in_field = SymBoolExpr::and(cx, in_field);

    let opaque = symbolic_fixed_len_precompile_output(cx, algorithm, &input, input.len(), 96).bytes;
    let on_curve = opaque.word_at(cx, 64).nonzero_bool(cx);
    let succeeds = SymBoolExpr::and(cx, vec![in_field.clone(), on_curve]);
    let bytes = if number == 8 {
        let paired = opaque.word_at(cx, 0).nonzero_bool(cx);
        let paired = SymExpr::bool_word(cx, paired);
        SymBytes::word(cx, paired)
    } else {
        opaque.slice_concrete(cx, 0, 64)
    };
    let output = SymReturnData { len_word: SymExpr::constant(cx, U256::from(bytes.len())), bytes };
    Ok(Some(SymbolicBn254Call { in_field, succeeds, output }))
}

pub(crate) fn symbolic_modexp_precompile(
    cx: &mut SymCx,
    executor: &ExecutorView<'_>,
    input: &SymBytes,
    input_len: SymExpr,
    gas: u64,
) -> Result<Option<SymReturnData>, SymbolicError> {
    let spec_id = modexp_spec(executor);
    let input_len = input_len.as_usize_or("symbolic precompile input")?;
    if input_len > input.len() {
        return Err(SymbolicError::Unsupported("out-of-bounds symbolic precompile input"));
    }

    // The cost depends on the lengths and the exponent's leading word, read as evm2 does. Each
    // is bounded by the range of its bytes, and the cost grows with each of them.
    let [(min_base_len, max_base_len), (min_exp_len, max_exp_len), (min_mod_len, max_mod_len)] =
        [0, 32, 64].map(|offset| {
            let (min, max) = symbolic_input_word_range(cx, input, input_len, offset, 32);
            (min.saturating_to::<u64>(), max.saturating_to::<u64>())
        });
    if spec_id.enables(SpecId::OSAKA) {
        // EIP-7823 rejects any length above 1024 bytes.
        let limit = MODEXP_INPUT_SIZE_LIMIT as u64;
        if [min_base_len, min_exp_len, min_mod_len].into_iter().any(|len| len > limit) {
            return Ok(None);
        }
        if [max_base_len, max_exp_len, max_mod_len].into_iter().any(|len| len > limit) {
            return Err(SymbolicError::Unsupported("symbolic modexp length header"));
        }
    }
    let (min_exp_highp, max_exp_highp) = if min_base_len == max_base_len
        && let Some(exp_offset) =
            usize::try_from(min_base_len).ok().and_then(|base_len| base_len.checked_add(96))
    {
        let (min, _) = symbolic_input_word_range(
            cx,
            input,
            input_len,
            exp_offset,
            min_exp_len.min(32) as usize,
        );
        let (_, max) = symbolic_input_word_range(
            cx,
            input,
            input_len,
            exp_offset,
            max_exp_len.min(32) as usize,
        );
        (min, max)
    } else {
        // The exponent's offset is symbolic, so its leading word can be any value of its length.
        (U256::ZERO, U256::MAX >> (256 - 8 * max_exp_len.min(32) as usize))
    };
    let min_gas = modexp_gas(spec_id, min_base_len, min_exp_len, min_mod_len, &min_exp_highp);
    let max_gas = modexp_gas(spec_id, max_base_len, max_exp_len, max_mod_len, &max_exp_highp);
    if !precompile_gas_fits(gas, min_gas, max_gas, "symbolic modexp precompile gas")? {
        return Ok(None);
    }

    if min_mod_len != max_mod_len {
        return Err(SymbolicError::Unsupported("symbolic modexp output length"));
    }
    let modulus_len = usize::try_from(min_mod_len)
        .ok()
        .filter(|modulus_len| *modulus_len <= 4096)
        .ok_or(SymbolicError::Unsupported("symbolic modexp output length"))?;
    Ok(Some(symbolic_fixed_len_precompile_output(cx, "modexp", input, input_len, modulus_len)))
}

/// Returns the hardfork whose modexp precompile the configured network has. Tempo keeps the one
/// before Osaka until T1C, although its EVM follows Osaka from the start.
fn modexp_spec(executor: &ExecutorView<'_>) -> SpecId {
    // Osaka's rejects this input, whose only nonzero length exceeds the limit of EIP-7823.
    let mut header = [0; 96];
    header[24..32].copy_from_slice(&(MODEXP_INPUT_SIZE_LIMIT as u64 + 1).to_be_bytes());
    match executor.precompiles.run(Address::with_last_byte(5), &header, u64::MAX) {
        Some(_) => executor.spec_id.min(SpecId::PRAGUE),
        None => executor.spec_id,
    }
}

/// Returns the gas the modexp precompile for `spec_id` charges for these lengths and leading
/// exponent word, as EIP-198, EIP-2565 (Berlin) and EIP-7883 (Osaka) define it.
///
/// This mirrors evm2's modexp gas calculation, which evm2 does not export.
fn modexp_gas(spec_id: SpecId, base_len: u64, exp_len: u64, mod_len: u64, exp_highp: &U256) -> u64 {
    let (min_price, multiplier, divisor) = if spec_id.enables(SpecId::OSAKA) {
        (500u64, 16u64, 1u64)
    } else if spec_id.enables(SpecId::BERLIN) {
        (200, 8, 3)
    } else {
        (0, 8, 20)
    };

    let max_len = base_len.max(mod_len);
    let words_squared = || {
        let words = U256::from(max_len.div_ceil(8));
        words * words
    };
    let multiplication_complexity = if spec_id.enables(SpecId::OSAKA) {
        if max_len <= 32 { U256::from(16) } else { words_squared() * U256::from(2) }
    } else if spec_id.enables(SpecId::BERLIN) {
        words_squared()
    } else {
        let x = U256::from(max_len);
        if max_len <= 64 {
            x * x
        } else if max_len <= 1_024 {
            x * x / U256::from(4) + U256::from(96) * x - U256::from(3_072)
        } else {
            x * x / U256::from(16) + U256::from(480) * x - U256::from(199_680)
        }
    };

    let exp_bits = exp_highp.bit_len() as u64;
    let iteration_count = if exp_len <= 32 {
        exp_bits.saturating_sub(1)
    } else {
        multiplier.saturating_mul(exp_len - 32).saturating_add(exp_bits.max(1) - 1)
    };
    let gas = multiplication_complexity * U256::from(iteration_count.max(1)) / U256::from(divisor);
    gas.saturating_to::<u64>().max(min_price)
}

/// Returns whether a precompile whose cost lies between `min_cost` and `max_cost` fits in
/// `gas`, or `Unsupported(reason)` when that depends on symbolic input.
const fn precompile_gas_fits(
    gas: u64,
    min_cost: u64,
    max_cost: u64,
    reason: &'static str,
) -> Result<bool, SymbolicError> {
    if max_cost <= gas {
        Ok(true)
    } else if min_cost > gas {
        Ok(false)
    } else {
        Err(SymbolicError::Unsupported(reason))
    }
}

/// Returns the 32 bytes of the address in the low 160 bits of `word`.
fn address_bytes(cx: &mut SymCx, word: &SymExpr) -> Vec<SymExpr> {
    let mut bytes = vec![SymExpr::zero(cx); 12];
    bytes.extend((12..32).map(|idx| byte_word(cx, U256::from(idx), word.clone())));
    bytes
}

/// Returns the smallest and largest big-endian values of the `len` input bytes at `offset`,
/// taking each symbolic byte as `0x00` and `0xff` and each byte past `input_len` as zero.
fn symbolic_input_word_range(
    cx: &mut SymCx,
    input: &SymBytes,
    input_len: usize,
    offset: usize,
    len: usize,
) -> (U256, U256) {
    let (mut min, mut max) = (U256::ZERO, U256::ZERO);
    for idx in offset..offset.saturating_add(len) {
        let byte = if idx < input_len { input.byte(cx, idx).as_const() } else { Some(U256::ZERO) };
        min = (min << 8) | byte.unwrap_or_default();
        max = (max << 8) | byte.unwrap_or(U256::from(0xff));
    }
    (min, max)
}

pub(crate) fn symbolic_fixed_len_precompile_output(
    cx: &mut SymCx,
    algorithm: &'static str,
    input: &SymBytes,
    input_len: usize,
    output_len: usize,
) -> SymReturnData {
    let input_len_word = SymExpr::constant(cx, U256::from(input_len));
    let input = input.materialize(cx);
    let mut bytes = Vec::with_capacity(output_len);
    for chunk in 0..output_len.div_ceil(32) {
        let mut chunk_input = Vec::with_capacity(input.len() + 1);
        chunk_input.push(SymExpr::constant(cx, U256::from(chunk)));
        chunk_input.extend(input.iter().cloned());
        bytes.extend(
            symbolic_hash_word_with_len(cx, algorithm, chunk_input, input_len_word.clone())
                .into_byte_exprs(cx),
        );
    }
    bytes.truncate(output_len);
    SymReturnData::from_byte_exprs(cx, bytes)
}

/// Returns the SHA256 hash of `input`, as the SHA256 precompile computes it.
pub(crate) fn sha256_word(input: &[u8]) -> U256 {
    let output = hash::run_sha256(input, &mut GasTracker::new(u64::MAX))
        .expect("SHA256 succeeds with unlimited gas");
    U256::from_be_slice(output.bytes())
}
