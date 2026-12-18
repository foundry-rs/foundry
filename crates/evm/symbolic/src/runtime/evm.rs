use super::*;
use alloy_sol_types::{
    Panic, PanicKind, Revert, SolError,
    abi::{AbiDecoderConfig, decode_with_config, token::PackedSeqToken},
};
use foundry_evm::core::decode::ASSERTION_FAILED_PREFIX;

pub(crate) fn exp_expr_for_concrete_exponent(
    cx: &mut SymCx,
    base: SymExpr,
    exponent: usize,
) -> SymExpr {
    if exponent == 0 {
        return SymExpr::one(cx);
    }
    if let Some(base) = base.as_const() {
        return SymExpr::constant(cx, base.wrapping_pow(U256::from(exponent)));
    }

    let mut expr = base.clone();
    for _ in 1..exponent {
        expr = SymExpr::binop(cx, SymBinOp::Mul, expr, base.clone());
    }
    expr
}

pub(crate) fn signextend(byte_index: U256, value: U256) -> U256 {
    if byte_index >= U256::from(32) {
        return value;
    }
    let bit_index = usize::try_from(byte_index).expect("checked byte index") * 8 + 7;
    let sign_bit = U256::ONE << bit_index;
    let mask = sign_bit - U256::ONE;
    if (value & sign_bit).is_zero() { value & mask } else { value | !mask }
}

pub(crate) fn signextend_word(cx: &mut SymCx, byte_index: U256, value: SymExpr) -> SymExpr {
    if byte_index >= U256::from(32) {
        return value;
    }
    if let Some(value) = value.as_const() {
        return SymExpr::constant(cx, signextend(byte_index, value));
    }
    let bit_index = usize::try_from(byte_index).expect("checked byte index") * 8 + 7;
    let sign_bit = U256::ONE << bit_index;
    let mask_value = sign_bit - U256::ONE;
    let sign_bit = SymExpr::constant(cx, sign_bit);
    let masked_sign = SymExpr::binop(cx, SymBinOp::And, value.clone(), sign_bit);
    let zero = SymExpr::zero(cx);
    let condition = SymBoolExpr::eq(cx, masked_sign, zero);
    let inverse_mask = SymExpr::constant(cx, !mask_value);
    let mask = SymExpr::constant(cx, mask_value);
    let masked = SymExpr::binop(cx, SymBinOp::And, value.clone(), mask);
    let extended = SymExpr::binop(cx, SymBinOp::Or, value, inverse_mask);
    SymExpr::ite(cx, condition, masked, extended)
}

/// Returns `(x, 2^b)` when `expr` is [`signextend_word`]'s sign extension of `x` from its bit `b`.
pub(crate) fn sign_extension_operands(expr: &SymExpr) -> Option<(&SymExpr, U256)> {
    let SymExprKind::Ite(condition, masked, extended) = expr.kind() else { return None };
    let SymBoolExprKind::Cmp(SymCmpOp::Eq, sign, zero) = condition.kind() else { return None };
    let SymExprKind::BinOp(SymBinOp::And, value, sign_bit) = sign.kind() else { return None };
    let sign_bit = sign_bit.as_const().filter(|bit| bit.is_power_of_two() && !bit.bit(255))?;
    let mask = sign_bit - U256::ONE;
    (zero.as_const() == Some(U256::ZERO)
        && matches!(masked.kind(), SymExprKind::BinOp(SymBinOp::And, v, m)
            if v == value && m.as_const() == Some(mask))
        && matches!(extended.kind(), SymExprKind::BinOp(SymBinOp::Or, v, m)
            if v == value && m.as_const() == Some(!mask)))
    .then_some((value, sign_bit))
}

pub(crate) fn signextend_word_dynamic(
    cx: &mut SymCx,
    byte_index: SymExpr,
    value: SymExpr,
) -> SymExpr {
    if let Some(byte_index) = byte_index.as_const() {
        return signextend_word(cx, byte_index, value);
    }

    let mut result = value.clone();
    for idx in (0..31).rev() {
        let idx_expr = SymExpr::constant(cx, U256::from(idx));
        let condition = SymBoolExpr::eq(cx, byte_index.clone(), idx_expr);
        let value = signextend_word(cx, U256::from(idx), value.clone());
        result = SymExpr::ite(cx, condition, value, result);
    }
    result
}

pub(crate) fn byte_word(cx: &mut SymCx, index: U256, word: SymExpr) -> SymExpr {
    if index >= U256::from(32) {
        return SymExpr::zero(cx);
    }
    let index = usize::try_from(index).expect("checked byte index");
    if let Some(word) = word.as_const() {
        SymExpr::constant(cx, U256::from(word.to_be_bytes::<32>()[index]))
    } else {
        byte_expr(cx, index, &word)
    }
}

pub(crate) fn byte_word_dynamic(cx: &mut SymCx, index: SymExpr, word: SymExpr) -> SymExpr {
    if let Some(index) = index.as_const() {
        return byte_word(cx, index, word);
    }

    let mut result = SymExpr::zero(cx);
    if let Some(word) = word.as_const() {
        let bytes = word.to_be_bytes::<32>();
        for idx in (0..32).rev() {
            let idx_expr = SymExpr::constant(cx, U256::from(idx));
            let condition = SymBoolExpr::eq(cx, index.clone(), idx_expr);
            let byte = SymExpr::constant(cx, U256::from(bytes[idx]));
            result = SymExpr::ite(cx, condition, byte, result);
        }
    } else {
        for idx in (0..32).rev() {
            let idx_expr = SymExpr::constant(cx, U256::from(idx));
            let condition = SymBoolExpr::eq(cx, index.clone(), idx_expr);
            let byte = byte_expr(cx, idx, &word);
            result = SymExpr::ite(cx, condition, byte, result);
        }
    }
    result
}

/// Returns the number of leading zero bits in `value`, or 256 when it is zero.
pub(crate) fn clz_word(cx: &mut SymCx, value: SymExpr) -> SymExpr {
    if let Some(value) = value.as_const() {
        return SymExpr::constant(cx, U256::from(value.leading_zeros()));
    }

    // Binary search: shift out high zero halves and add their widths.
    let mut count = SymExpr::zero(cx);
    let mut word = value.clone();
    for bits in [128, 64, 32, 16, 8, 4, 2, 1] {
        let high_zero =
            SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &word, U256::ONE << (256 - bits));
        let added = SymExpr::constant(cx, U256::from(bits));
        let added_count = SymExpr::binop(cx, SymBinOp::Add, count.clone(), added);
        count = SymExpr::ite(cx, high_zero.clone(), added_count, count);
        let shifted = shift_left(cx, word.clone(), bits);
        word = SymExpr::ite(cx, high_zero, shifted, word);
    }
    let is_zero = SymBoolExpr::eq_word_const(cx, &value, U256::ZERO);
    let full = SymExpr::constant(cx, U256::from(256));
    SymExpr::ite(cx, is_zero, full, count)
}

/// Returns the byte extraction expression for a symbolic word.
pub(crate) fn byte_expr(cx: &mut SymCx, index: usize, expr: &SymExpr) -> SymExpr {
    debug_assert!(index < 32);
    if let Some(byte) = expr.known_byte(index) {
        return SymExpr::constant(cx, U256::from(byte));
    }
    expr.extracted_byte(cx, index)
}

pub(crate) fn shift_left(cx: &mut SymCx, value: SymExpr, bits: usize) -> SymExpr {
    if let Some(value) = value.as_const() {
        SymExpr::constant(cx, value << bits)
    } else {
        let bits = SymExpr::constant(cx, U256::from(bits));
        SymExpr::binop(cx, SymBinOp::Shl, value, bits)
    }
}

pub(crate) fn is_assertion_revert(data: &[u8]) -> bool {
    Panic::abi_decode(data).is_ok_and(|panic| panic.kind() == Some(PanicKind::Assert))
        || is_revert_assertion_failure(data)
}

pub(crate) fn cheatcode_error_revert_condition(
    cx: &mut SymCx,
    data: &SymReturnData,
) -> Option<SymBoolExpr> {
    let selector = SymBytes::concrete(cx, Vm::CheatcodeError::SELECTOR.to_vec());
    let prefix = data.bytes.prefix_condition(cx, &selector)?;
    let selector_len = SymExpr::constant(cx, U256::from(selector.len()));
    let has_selector = SymBoolExpr::cmp_word_expr(cx, SymCmpOp::Uge, &data.len_word, selector_len);
    Some(SymBoolExpr::and(cx, vec![has_selector, prefix]))
}

/// Returns the condition under which symbolic revert data is an assertion failure: a
/// `Panic(0x01)` or an `Error(string)` whose message contains the assertion prefix.
pub(crate) fn assertion_revert_condition(
    cx: &mut SymCx,
    data: &SymReturnData,
) -> Option<SymBoolExpr> {
    let mut encodings = Vec::new();
    let panic = SymBytes::concrete(cx, Panic::from(PanicKind::Assert).abi_encode());
    if let Some(prefix) = data.bytes.prefix_condition(cx, &panic) {
        let len = SymExpr::constant(cx, U256::from(panic.len()));
        let has_len = SymBoolExpr::cmp_word_expr(cx, SymCmpOp::Uge, &data.len_word, len);
        encodings.push(SymBoolExpr::and(cx, vec![has_len, prefix]));
    }
    encodings.extend(assertion_message_condition(cx, data));
    (!encodings.is_empty()).then(|| SymBoolExpr::or(cx, encodings))
}

/// Returns the condition under which symbolic revert data is an `Error(string)` whose message
/// contains the assertion prefix, validated like `is_revert_assertion_failure`: the prefix may lie
/// anywhere in the message, also in its symbolic bytes, the message must be within the data, and
/// a message of concrete length must be valid UTF-8. A symbolic length leaves the UTF-8 check to
/// replay, which rejects a model that breaks it.
fn assertion_message_condition(cx: &mut SymCx, data: &SymReturnData) -> Option<SymBoolExpr> {
    let mut header = Revert::SELECTOR.to_vec();
    header.extend(U256::from(32).to_be_bytes::<32>());
    let header = SymBytes::concrete(cx, header);
    let header = data.bytes.prefix_condition(cx, &header)?;
    let max_len = data.len().checked_sub(ERROR_DATA_MIN_LEN)?;
    let message_len = data.bytes.word_at(cx, 36);
    let available = match message_len.as_const() {
        Some(len) => usize::try_from(len).ok().filter(|len| *len <= max_len)?,
        None => max_len,
    };
    let message = (ERROR_DATA_MIN_LEN..ERROR_DATA_MIN_LEN + available)
        .map(|offset| data.bytes.byte(cx, offset))
        .collect::<Vec<_>>();
    let prefix = ASSERTION_FAILED_PREFIX.as_bytes();
    let mut windows = Vec::new();
    'windows: for start in 0..=available.checked_sub(prefix.len())? {
        let mut window = Vec::with_capacity(prefix.len() + 1);
        for (byte, expected) in message[start..].iter().zip(prefix) {
            let eq = SymBoolExpr::eq_word_const(cx, byte, U256::from(*expected));
            if eq.as_const() == Some(false) {
                continue 'windows;
            }
            window.push(eq);
        }
        let end = U256::from(start + prefix.len());
        window.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Uge, &message_len, end));
        windows.push(SymBoolExpr::and(cx, window));
    }
    if windows.is_empty() {
        return None;
    }
    let mut conditions = vec![header, SymBoolExpr::or(cx, windows)];
    if message_len.as_const().is_some() {
        conditions.extend(utf8_conditions(cx, &message));
    } else {
        let max_len = U256::from(max_len);
        conditions.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &message_len, max_len));
    }
    let min_len = SymExpr::constant(cx, U256::from(ERROR_DATA_MIN_LEN));
    let end = SymExpr::binop(cx, SymBinOp::Add, message_len, min_len);
    conditions.push(SymBoolExpr::cmp_word_expr(cx, SymCmpOp::Uge, &data.len_word, end));
    Some(SymBoolExpr::and(cx, conditions))
}

pub(crate) fn is_revert_assertion_failure(data: &[u8]) -> bool {
    if data.len() < ERROR_DATA_MIN_LEN {
        return false;
    }
    let Some(data) = data.strip_prefix(&Revert::SELECTOR) else { return false };
    // Decode a borrowed token to preserve strict UTF-8 checks without allocating a String.
    let config = AbiDecoderConfig::new().memory_limit(data.len());
    decode_with_config::<PackedSeqToken<'_>>(data, config)
        .ok()
        .and_then(|message| std::str::from_utf8(message.0).ok())
        .is_some_and(|message| message.contains(ASSERTION_FAILED_PREFIX))
}
