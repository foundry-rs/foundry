use alloy_sol_types::{SolError, SolType, sol_data};
use foundry_cheatcodes_spec::Vm::{self, *};
use foundry_common::wallet::private_key_from_u256;

use super::*;

pub(crate) const fn foundry_cheatcode_min_input_size(selector: [u8; 4]) -> Option<usize> {
    match selector {
        recordLogsCall::SELECTOR
        | recordCall::SELECTOR
        | stopRecordCall::SELECTOR
        | assumeNoRevert_0Call::SELECTOR
        | getRecordedLogsCall::SELECTOR
        | getRecordedLogsJsonCall::SELECTOR
        | expectRevert_0Call::SELECTOR
        | expectEmit_2Call::SELECTOR
        | expectEmitAnonymous_2Call::SELECTOR
        | clearMockedCallsCall::SELECTOR
        | stopPrankCall::SELECTOR
        | readCallersCall::SELECTOR
        | getWalletsCall::SELECTOR
        | snapshotCall::SELECTOR
        | snapshotStateCall::SELECTOR
        | deleteSnapshotsCall::SELECTOR
        | deleteStateSnapshotsCall::SELECTOR
        | activeForkCall::SELECTOR
        | getChainIdCall::SELECTOR
        | getBlobhashesCall::SELECTOR
        | getBlobBaseFeeCall::SELECTOR
        | getBlockNumberCall::SELECTOR
        | getBlockTimestampCall::SELECTOR
        | getSlotNumberCall::SELECTOR
        | pauseGasMeteringCall::SELECTOR
        | resumeGasMeteringCall::SELECTOR
        | resetGasMeteringCall::SELECTOR
        | isIsolateModeCall::SELECTOR
        | lastCallGasCall::SELECTOR
        | lastFrameGasCall::SELECTOR
        | stopExpectSafeMemoryCall::SELECTOR
        | stopSnapshotGas_0Call::SELECTOR
        | getEvmVersionCall::SELECTOR
        | getFoundryVersionCall::SELECTOR
        | verbosityCall::SELECTOR
        | projectRootCall::SELECTOR
        | unixTimeCall::SELECTOR
        | noAccessListCall::SELECTOR
        | randomUint_0Call::SELECTOR
        | randomInt_0Call::SELECTOR
        | randomAddressCall::SELECTOR
        | randomBoolCall::SELECTOR
        | randomBytes4Call::SELECTOR
        | randomBytes8Call::SELECTOR => Some(abi_static_input_size(0)),
        assumeCall::SELECTOR
        | skip_0Call::SELECTOR
        | skip_1Call::SELECTOR
        | assumeNoRevert_1Call::SELECTOR
        | assumeNoRevert_2Call::SELECTOR
        | accessesCall::SELECTOR
        | expectRevert_1Call::SELECTOR
        | expectRevert_3Call::SELECTOR
        | expectRevert_6Call::SELECTOR
        | expectPartialRevert_0Call::SELECTOR
        | expectEmit_3Call::SELECTOR
        | expectEmit_6Call::SELECTOR
        | expectEmitAnonymous_3Call::SELECTOR
        | prank_0Call::SELECTOR
        | startPrank_0Call::SELECTOR
        | addrCall::SELECTOR
        | rememberKeyCall::SELECTOR
        | toString_0Call::SELECTOR
        | toString_1Call::SELECTOR
        | toString_2Call::SELECTOR
        | toString_3Call::SELECTOR
        | toString_4Call::SELECTOR
        | toString_5Call::SELECTOR
        | parseBytesCall::SELECTOR
        | parseAddressCall::SELECTOR
        | parseUintCall::SELECTOR
        | parseIntCall::SELECTOR
        | parseBytes32Call::SELECTOR
        | parseBoolCall::SELECTOR
        | toLowercaseCall::SELECTOR
        | toUppercaseCall::SELECTOR
        | trimCall::SELECTOR
        | toBase64_0Call::SELECTOR
        | toBase64_1Call::SELECTOR
        | toBase64URL_0Call::SELECTOR
        | toBase64URL_1Call::SELECTOR
        | breakpoint_0Call::SELECTOR
        | setEvmVersionCall::SELECTOR
        | sleepCall::SELECTOR
        | accessListCall::SELECTOR
        | getNonce_0Call::SELECTOR
        | resetNonceCall::SELECTOR
        | allowCheatcodesCall::SELECTOR
        | makePersistent_0Call::SELECTOR
        | makePersistent_3Call::SELECTOR
        | revokePersistent_0Call::SELECTOR
        | revokePersistent_1Call::SELECTOR
        | isPersistentCall::SELECTOR
        | selectForkCall::SELECTOR
        | createFork_0Call::SELECTOR
        | createSelectFork_0Call::SELECTOR
        | rollFork_0Call::SELECTOR
        | rollFork_1Call::SELECTOR
        | revertToCall::SELECTOR
        | revertToStateCall::SELECTOR
        | revertToAndDeleteCall::SELECTOR
        | revertToStateAndDeleteCall::SELECTOR
        | deleteSnapshotCall::SELECTOR
        | deleteStateSnapshotCall::SELECTOR
        | warpCall::SELECTOR
        | rollCall::SELECTOR
        | rollSlotCall::SELECTOR
        | prevrandao_0Call::SELECTOR
        | prevrandao_1Call::SELECTOR
        | feeCall::SELECTOR
        | blobBaseFeeCall::SELECTOR
        | chainIdCall::SELECTOR
        | difficultyCall::SELECTOR
        | coinbaseCall::SELECTOR
        | txGasPriceCall::SELECTOR
        | getLabelCall::SELECTOR
        | snapshotGasLastCall_0Call::SELECTOR
        | snapshotGasLastFrame_0Call::SELECTOR
        | startSnapshotGas_0Call::SELECTOR
        | stopSnapshotGas_1Call::SELECTOR
        | coolCall::SELECTOR
        | isContextCall::SELECTOR
        | assertTrue_0Call::SELECTOR
        | assertTrue_1Call::SELECTOR
        | assertFalse_0Call::SELECTOR
        | assertFalse_1Call::SELECTOR
        | randomUint_2Call::SELECTOR
        | randomInt_1Call::SELECTOR
        | randomBytesCall::SELECTOR => Some(abi_static_input_size(1)),
        expectRevert_4Call::SELECTOR
        | expectRevert_7Call::SELECTOR
        | expectRevert_9Call::SELECTOR
        | expectPartialRevert_1Call::SELECTOR
        | expectEmit_7Call::SELECTOR
        | prank_1Call::SELECTOR
        | prank_2Call::SELECTOR
        | startPrank_1Call::SELECTOR
        | startPrank_2Call::SELECTOR
        | sign_1Call::SELECTOR
        | signCompact_1Call::SELECTOR
        | deriveKey_0Call::SELECTOR
        | splitCall::SELECTOR
        | indexOfCall::SELECTOR
        | containsCall::SELECTOR
        | breakpoint_1Call::SELECTOR
        | expectSafeMemoryCall::SELECTOR
        | expectSafeMemoryCallCall::SELECTOR
        | loadCall::SELECTOR
        | makePersistent_1Call::SELECTOR
        | computeCreateAddressCall::SELECTOR
        | computeCreate2Address_1Call::SELECTOR
        | setBlockhashCall::SELECTOR
        | dealCall::SELECTOR
        | setNonceCall::SELECTOR
        | setNonceUnsafeCall::SELECTOR
        | createFork_1Call::SELECTOR
        | createFork_2Call::SELECTOR
        | createSelectFork_1Call::SELECTOR
        | createSelectFork_2Call::SELECTOR
        | rollFork_2Call::SELECTOR
        | rollFork_3Call::SELECTOR
        | labelCall::SELECTOR
        | snapshotValue_0Call::SELECTOR
        | snapshotGasLastCall_1Call::SELECTOR
        | snapshotGasLastFrame_1Call::SELECTOR
        | startSnapshotGas_1Call::SELECTOR
        | stopSnapshotGas_2Call::SELECTOR
        | warmSlotCall::SELECTOR
        | coolSlotCall::SELECTOR
        | assertEq_2Call::SELECTOR
        | assertEq_3Call::SELECTOR
        | assertEq_4Call::SELECTOR
        | assertEq_5Call::SELECTOR
        | assertEq_6Call::SELECTOR
        | assertEq_7Call::SELECTOR
        | assertEq_8Call::SELECTOR
        | assertEq_9Call::SELECTOR
        | assertEq_0Call::SELECTOR
        | assertEq_1Call::SELECTOR
        | assertNotEq_2Call::SELECTOR
        | assertNotEq_3Call::SELECTOR
        | assertNotEq_4Call::SELECTOR
        | assertNotEq_5Call::SELECTOR
        | assertNotEq_6Call::SELECTOR
        | assertNotEq_7Call::SELECTOR
        | assertNotEq_8Call::SELECTOR
        | assertNotEq_9Call::SELECTOR
        | assertNotEq_0Call::SELECTOR
        | assertNotEq_1Call::SELECTOR
        | assertLt_0Call::SELECTOR
        | assertLt_1Call::SELECTOR
        | assertLe_0Call::SELECTOR
        | assertLe_1Call::SELECTOR
        | assertGt_0Call::SELECTOR
        | assertGt_1Call::SELECTOR
        | assertGe_0Call::SELECTOR
        | assertGe_1Call::SELECTOR
        | assertLt_2Call::SELECTOR
        | assertLt_3Call::SELECTOR
        | assertGt_2Call::SELECTOR
        | assertGt_3Call::SELECTOR
        | assertLe_2Call::SELECTOR
        | assertLe_3Call::SELECTOR
        | assertGe_2Call::SELECTOR
        | assertGe_3Call::SELECTOR
        | assertEq_14Call::SELECTOR
        | assertEq_15Call::SELECTOR
        | assertEq_16Call::SELECTOR
        | assertEq_17Call::SELECTOR
        | assertEq_18Call::SELECTOR
        | assertEq_19Call::SELECTOR
        | assertEq_20Call::SELECTOR
        | assertEq_21Call::SELECTOR
        | assertEq_22Call::SELECTOR
        | assertEq_23Call::SELECTOR
        | assertEq_24Call::SELECTOR
        | assertEq_25Call::SELECTOR
        | assertEq_26Call::SELECTOR
        | assertEq_27Call::SELECTOR
        | assertNotEq_14Call::SELECTOR
        | assertNotEq_15Call::SELECTOR
        | assertNotEq_16Call::SELECTOR
        | assertNotEq_17Call::SELECTOR
        | assertNotEq_18Call::SELECTOR
        | assertNotEq_19Call::SELECTOR
        | assertNotEq_20Call::SELECTOR
        | assertNotEq_21Call::SELECTOR
        | assertNotEq_22Call::SELECTOR
        | assertNotEq_23Call::SELECTOR
        | assertNotEq_24Call::SELECTOR
        | assertNotEq_25Call::SELECTOR
        | assertNotEq_26Call::SELECTOR
        | assertNotEq_27Call::SELECTOR
        | randomUint_1Call::SELECTOR
        | registerSloadHookCall::SELECTOR
        | registerSstoreHookCall::SELECTOR => Some(abi_static_input_size(2)),
        expectRevert_10Call::SELECTOR
        | deriveKey_1Call::SELECTOR
        | deriveKey_2Call::SELECTOR
        | rememberKeys_0Call::SELECTOR
        | storeCall::SELECTOR
        | makePersistent_2Call::SELECTOR
        | snapshotValue_1Call::SELECTOR
        | replaceCall::SELECTOR
        | assertEqDecimal_0Call::SELECTOR
        | assertEqDecimal_2Call::SELECTOR
        | assertNotEqDecimal_0Call::SELECTOR
        | assertNotEqDecimal_2Call::SELECTOR
        | assertGtDecimal_0Call::SELECTOR
        | assertGtDecimal_2Call::SELECTOR
        | assertGeDecimal_0Call::SELECTOR
        | assertGeDecimal_2Call::SELECTOR
        | assertLtDecimal_0Call::SELECTOR
        | assertLtDecimal_2Call::SELECTOR
        | assertLeDecimal_0Call::SELECTOR
        | assertLeDecimal_2Call::SELECTOR
        | assertApproxEqAbs_0Call::SELECTOR
        | assertApproxEqAbs_2Call::SELECTOR
        | assertApproxEqRel_0Call::SELECTOR
        | assertApproxEqRel_2Call::SELECTOR
        | computeCreate2Address_0Call::SELECTOR
        | bound_0Call::SELECTOR
        | bound_1Call::SELECTOR
        | registerMappingSstoreHookCall::SELECTOR => Some(abi_static_input_size(3)),
        expectEmit_0Call::SELECTOR
        | deriveKey_3Call::SELECTOR
        | rememberKeys_1Call::SELECTOR
        | assertEqDecimal_1Call::SELECTOR
        | assertEqDecimal_3Call::SELECTOR
        | assertNotEqDecimal_1Call::SELECTOR
        | assertNotEqDecimal_3Call::SELECTOR
        | assertGtDecimal_1Call::SELECTOR
        | assertGtDecimal_3Call::SELECTOR
        | assertGeDecimal_1Call::SELECTOR
        | assertGeDecimal_3Call::SELECTOR
        | assertLtDecimal_1Call::SELECTOR
        | assertLtDecimal_3Call::SELECTOR
        | assertLeDecimal_1Call::SELECTOR
        | assertLeDecimal_3Call::SELECTOR
        | assertApproxEqAbs_1Call::SELECTOR
        | assertApproxEqAbs_3Call::SELECTOR
        | assertApproxEqRel_1Call::SELECTOR
        | assertApproxEqRel_3Call::SELECTOR
        | assertApproxEqAbsDecimal_0Call::SELECTOR
        | assertApproxEqAbsDecimal_2Call::SELECTOR
        | assertApproxEqRelDecimal_0Call::SELECTOR
        | assertApproxEqRelDecimal_2Call::SELECTOR => Some(abi_static_input_size(4)),
        expectEmitAnonymous_0Call::SELECTOR
        | expectEmit_1Call::SELECTOR
        | expectEmit_4Call::SELECTOR
        | assertApproxEqAbsDecimal_1Call::SELECTOR
        | assertApproxEqAbsDecimal_3Call::SELECTOR
        | assertApproxEqRelDecimal_1Call::SELECTOR
        | assertApproxEqRelDecimal_3Call::SELECTOR => Some(abi_static_input_size(5)),
        expectEmit_5Call::SELECTOR | expectEmitAnonymous_1Call::SELECTOR => {
            Some(abi_static_input_size(6))
        }
        _ => None,
    }
}

pub(crate) fn symbolic_vm_cheatcode_min_input_size(selector: [u8; 4]) -> Option<usize> {
    SymbolicVmCheatcode::from_selector(selector)
        .map(|cheatcode| abi_static_input_size(cheatcode.min_input_words()))
}

pub(crate) const fn abi_static_input_size(words: usize) -> usize {
    4 + words * 32
}

pub(crate) fn abi_bytes_return(cx: &mut SymCx, bytes: Vec<SymExpr>) -> SymReturnData {
    let len = SymExpr::constant(cx, U256::from(bytes.len()));
    abi_bytes_return_with_len(cx, len, bytes)
}

pub(crate) fn abi_bytes_return_with_len(
    cx: &mut SymCx,
    len: SymExpr,
    bytes: Vec<SymExpr>,
) -> SymReturnData {
    let mut out = SymExpr::constant(cx, U256::from(32)).into_byte_exprs(cx);
    out.extend(len.into_byte_exprs(cx));
    out.extend(bytes.iter().cloned());
    out.resize_with(64 + bytes.len().next_multiple_of(32), || SymExpr::zero(cx));
    SymReturnData::from_byte_exprs(cx, out)
}

pub(crate) fn abi_concrete_bytes_return(cx: &mut SymCx, bytes: &[u8]) -> SymReturnData {
    SymReturnData::from_concrete_bytes(cx, sol_data::Bytes::abi_encode(bytes))
}

pub(crate) fn abi_concrete_value_return(cx: &mut SymCx, value: DynSolValue) -> SymReturnData {
    SymReturnData::from_concrete_bytes(cx, value.abi_encode())
}

pub(crate) fn error_string_return_data(cx: &mut SymCx, reason: &str) -> SymReturnData {
    let bytes = Vm::CheatcodeError { message: reason.to_string() }.abi_encode();
    SymReturnData::from_concrete_bytes(cx, bytes)
}

pub(crate) fn recorded_logs_return_data(cx: &mut SymCx, logs: Vec<SymbolicLog>) -> SymReturnData {
    let value = SymbolicAbiValue::Array {
        elements: logs
            .into_iter()
            .map(|log| {
                let (topics, data_len, data, emitter) = log.into_parts();
                let topics = topics
                    .iter()
                    .cloned()
                    .map(|topic| SymbolicAbiValue::FixedBytes {
                        bytes: topic.into_bytes(cx),
                        size: 32,
                    })
                    .collect();
                SymbolicAbiValue::Tuple {
                    elements: vec![
                        SymbolicAbiValue::Array { elements: topics },
                        SymbolicAbiValue::Bytes { len: data_len, bytes: data },
                        SymbolicAbiValue::Address {
                            word: SymExpr::constant(cx, address_word(emitter)),
                        },
                    ],
                }
            })
            .collect(),
    };
    let bytes = encode_sequence(cx, std::iter::once(&value));
    SymReturnData::from_bytes(cx, bytes)
}

pub(crate) fn recorded_logs_json_return_data(
    cx: &mut SymCx,
    logs: Vec<SymbolicLog>,
) -> Result<SymReturnData, SymbolicError> {
    let mut bytes = Vec::new();
    push_ascii(cx, &mut bytes, "[");
    for (log_idx, log) in logs.into_iter().enumerate() {
        let (topics, data_len, data, emitter) = log.into_parts();
        if log_idx > 0 {
            push_ascii(cx, &mut bytes, ",");
        }
        push_ascii(cx, &mut bytes, "{\"topics\":[");
        for (topic_idx, topic) in topics.iter().cloned().enumerate() {
            if topic_idx > 0 {
                push_ascii(cx, &mut bytes, ",");
            }
            push_ascii(cx, &mut bytes, "\"0x");
            push_hex_word(cx, &mut bytes, topic);
            push_ascii(cx, &mut bytes, "\"");
        }
        push_ascii(cx, &mut bytes, "],\"data\":\"0x");

        let len = data_len.as_const_or("symbolic vm.getRecordedLogsJson data length").and_then(
            |len| {
                usize::try_from(len).map_err(|_| {
                    SymbolicError::Unsupported("symbolic vm.getRecordedLogsJson data length")
                })
            },
        )?;
        if len > data.len() {
            return Err(SymbolicError::Unsupported("symbolic vm.getRecordedLogsJson data length"));
        }
        for idx in 0..len {
            let byte = data.byte(cx, idx);
            push_hex_byte(cx, &mut bytes, byte);
        }

        push_ascii(cx, &mut bytes, "\",\"emitter\":\"");
        push_ascii(cx, &mut bytes, &format!("{emitter}"));
        push_ascii(cx, &mut bytes, "\"}");
    }
    push_ascii(cx, &mut bytes, "]");
    Ok(abi_bytes_return(cx, bytes))
}

pub(crate) fn accesses_return_data(
    cx: &mut SymCx,
    record: Option<&AccessRecord>,
    target: Address,
) -> SymReturnData {
    let reads = record.map(|record| record.read_slots(target)).unwrap_or_default();
    let writes = record.map(|record| record.write_slots(target)).unwrap_or_default();
    let values = [storage_slots_abi_array(cx, reads), storage_slots_abi_array(cx, writes)];
    let bytes = encode_sequence(cx, values.iter());
    SymReturnData::from_bytes(cx, bytes)
}

pub(crate) fn complete_cheatcode_call(
    cx: &mut SymCx,
    state: &mut PathState,
    out_offset: SymExpr,
    out_size: &BoundedCopySize,
    return_data: SymReturnData,
) -> Result<(), SymbolicError> {
    state.return_data = return_data;
    state.copy_call_output_offset(cx, out_offset, out_size)?;
    state.stack.push(SymExpr::one(cx))?;
    Ok(())
}

/// Completes a cheatcode call that reverts with `return_data`, which can be the reverter of a
/// pending `vm.expectRevert` or `vm.assumeNoRevert`, including one this frame set.
pub(crate) fn revert_cheatcode_call(
    cx: &mut SymCx,
    state: &mut PathState,
    out_offset: SymExpr,
    out_size: &BoundedCopySize,
    return_data: SymReturnData,
) -> Result<(), SymbolicError> {
    state.first_failed_callee.get_or_insert(CHEATCODE_ADDRESS);
    state.first_reverted_callee.get_or_insert(CHEATCODE_ADDRESS);
    if let Some(assumption) = &mut state.assume_no_revert_next_call {
        assumption.reverted_by.get_or_insert(CHEATCODE_ADDRESS);
    }
    state.return_data = return_data;
    state.copy_call_output_offset(cx, out_offset, out_size)?;
    state.stack.push(SymExpr::zero(cx))?;
    Ok(())
}

pub(crate) fn storage_slots_abi_array(cx: &mut SymCx, slots: Vec<SymExpr>) -> SymbolicAbiValue {
    SymbolicAbiValue::Array {
        elements: slots
            .into_iter()
            .map(|slot| SymbolicAbiValue::FixedBytes { bytes: slot.into_bytes(cx), size: 32 })
            .collect(),
    }
}

pub(crate) fn push_ascii(cx: &mut SymCx, out: &mut Vec<SymExpr>, value: &str) {
    out.extend(value.bytes().map(|byte| SymExpr::constant(cx, U256::from(byte))));
}

pub(crate) fn push_hex_word(cx: &mut SymCx, out: &mut Vec<SymExpr>, word: SymExpr) {
    for byte in word.into_byte_exprs(cx) {
        push_hex_byte(cx, out, byte);
    }
}

pub(crate) fn push_hex_byte(cx: &mut SymCx, out: &mut Vec<SymExpr>, byte: SymExpr) {
    let byte = byte.low_byte(cx);
    let (high, low) = if let Some(value) = byte.as_const() {
        (
            SymExpr::constant(cx, U256::from(value.to::<u8>() >> 4)),
            SymExpr::constant(cx, U256::from(value.to::<u8>() & 0x0f)),
        )
    } else {
        let expr = byte;
        let shift = SymExpr::constant(cx, U256::from(4));
        let mask = SymExpr::constant(cx, U256::from(0x0f));
        (
            SymExpr::binop(cx, SymBinOp::Shr, expr.clone(), shift),
            SymExpr::binop(cx, SymBinOp::And, expr, mask),
        )
    };
    out.push(hex_nibble_ascii(cx, high));
    out.push(hex_nibble_ascii(cx, low));
}

pub(crate) fn hex_nibble_ascii(cx: &mut SymCx, nibble: SymExpr) -> SymExpr {
    let nibble = nibble.low_byte(cx);
    if let Some(value) = nibble.as_const() {
        let nibble = value.to::<u8>() & 0x0f;
        let byte = if nibble < 10 { b'0' + nibble } else { b'a' + (nibble - 10) };
        SymExpr::constant(cx, U256::from(byte))
    } else {
        let ten = SymExpr::constant(cx, U256::from(10));
        let condition = SymBoolExpr::cmp_word_expr(cx, SymCmpOp::Ult, &nibble, ten);
        let zero = SymExpr::constant(cx, U256::from(b'0'));
        let digit = SymExpr::binop(cx, SymBinOp::Add, nibble.clone(), zero);
        let alpha_base = SymExpr::constant(cx, U256::from(b'a' - 10));
        let alpha = SymExpr::binop(cx, SymBinOp::Add, nibble, alpha_base);
        SymExpr::ite(cx, condition, digit, alpha)
    }
}

pub(crate) fn read_abi_word_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
) -> Result<SymExpr, SymbolicError> {
    memory.load_word(cx, args_offset + index * 32)
}

pub(crate) fn read_abi_concrete_word_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<U256, SymbolicError> {
    read_abi_word_arg(cx, memory, args_offset, index)?.as_const_or(reason)
}

pub(crate) fn read_abi_constrained_word_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<U256, SymbolicError> {
    let word = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
    state.expect_constrained_word(cx, word, reason)
}

pub(crate) fn read_abi_constrained_address_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<Address, SymbolicError> {
    let word = read_abi_word_arg(cx, &state.memory, args_offset, index)?.address_operand(cx);
    Ok(word_to_address(state.expect_constrained_word(cx, word, reason)?))
}

pub(crate) fn read_abi_address_or_symbolic_slot_arg(
    cx: &mut SymCx,
    state: &mut PathState,
    args_offset: usize,
    index: usize,
) -> Result<Address, SymbolicError> {
    let word = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
    Ok(state.address_or_symbolic_slot(cx, word))
}

/// Reads an address argument as a word, pinned to its constant when path constraints force one.
pub(crate) fn read_abi_address_word_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
) -> Result<SymExpr, SymbolicError> {
    let word = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
    Ok(state.constrained_word(cx, &word).map_or(word, |value| SymExpr::constant(cx, value)))
}

pub(crate) fn read_abi_address_word_or_symbolic_slot_arg(
    cx: &mut SymCx,
    state: &mut PathState,
    args_offset: usize,
    index: usize,
) -> Result<(Address, SymExpr), SymbolicError> {
    let word = read_abi_word_arg(cx, &state.memory, args_offset, index)?.address_operand(cx);
    let address = state.address_or_symbolic_slot(cx, word.clone());
    Ok((address, word))
}

pub(crate) fn read_abi_address_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<Address, SymbolicError> {
    Ok(word_to_address(read_abi_concrete_word_arg(cx, memory, args_offset, index, reason)?))
}

pub(crate) fn read_abi_bool_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<bool, SymbolicError> {
    Ok(!read_abi_concrete_word_arg(cx, memory, args_offset, index, reason)?.is_zero())
}

pub(crate) fn read_abi_u64_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<u64, SymbolicError> {
    let value = read_abi_concrete_word_arg(cx, memory, args_offset, index, reason)?;
    u64::try_from(value).map_err(|_| SymbolicError::Unsupported(reason))
}

pub(crate) fn read_abi_u32_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<u32, SymbolicError> {
    let value = read_abi_concrete_word_arg(cx, memory, args_offset, index, reason)?;
    u32::try_from(value).map_err(|_| SymbolicError::Unsupported(reason))
}

pub(crate) fn read_abi_bytes4_words_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
) -> Vec<SymExpr> {
    memory.read_byte_exprs(cx, args_offset + index * 32, 4)
}

pub(crate) fn read_abi_dynamic_bytes_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<Vec<u8>, SymbolicError> {
    let offset =
        usize::try_from(read_abi_concrete_word_arg(cx, memory, args_offset, index, reason)?)
            .map_err(|_| SymbolicError::Unsupported(reason))?;
    let len_offset = args_offset.checked_add(offset).ok_or(SymbolicError::Unsupported(reason))?;
    let data_offset = len_offset.checked_add(32).ok_or(SymbolicError::Unsupported(reason))?;
    let len = memory.load_word(cx, len_offset)?.as_usize_or(reason)?;
    memory.read_concrete(cx, data_offset, len)
}

pub(crate) fn read_abi_symbolic_dynamic_bytes_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    max_len: usize,
    reason: &'static str,
) -> Result<SymBytes, SymbolicError> {
    let offset = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
    let offset = state.expect_constrained_usize(cx, offset, reason)?;
    let len_offset = args_offset.checked_add(offset).ok_or(SymbolicError::Unsupported(reason))?;
    let len = state.memory.load_word(cx, len_offset)?;
    let len = state.expect_constrained_usize(cx, len, reason)?;
    if len > max_len {
        return Err(SymbolicError::Unsupported(reason));
    }
    let data_offset = len_offset.checked_add(32).ok_or(SymbolicError::Unsupported(reason))?;
    Ok(state.memory.read_bytes(cx, data_offset, len))
}

/// Returns whether the first two of `arg_count` dynamic `bytes` or `string` arguments hold the same
/// bytes. Like an ABI decoder, it rejects arguments that end past `end`, the end of the input.
pub(crate) fn abi_dynamic_bytes_args_equal(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    arg_count: usize,
    end: usize,
) -> Result<SymBoolExpr, SymbolicError> {
    const REASON: &str = "symbolic vm.assertEq/assertNotEq bytes arguments";
    if args_offset.checked_add(arg_count * 32).is_none_or(|head_end| head_end > end) {
        return Err(SymbolicError::Unsupported(REASON));
    }
    let mut values = Vec::with_capacity(2);
    for index in 0..arg_count {
        let offset = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
        let offset = state.expect_constrained_usize(cx, offset, REASON)?;
        let len_offset =
            args_offset.checked_add(offset).ok_or(SymbolicError::Unsupported(REASON))?;
        let data_offset = len_offset
            .checked_add(32)
            .filter(|data_offset| *data_offset <= end)
            .ok_or(SymbolicError::Unsupported(REASON))?;
        let len = state.memory.load_word(cx, len_offset)?;
        let len = state.expect_constrained_usize(cx, len, REASON)?;
        if data_offset.checked_add(len).is_none_or(|data_end| data_end > end) {
            return Err(SymbolicError::Unsupported(REASON));
        }
        // A trailing error string only needs to be well formed.
        if index < 2 {
            values.push(state.memory.read_bytes(cx, data_offset, len));
        }
    }
    let (left, right) = (&values[0], &values[1]);
    let equal = if left.len() == right.len() { left.prefix_condition(cx, right) } else { None };
    Ok(equal.unwrap_or_else(|| SymBoolExpr::constant(cx, false)))
}

pub(crate) fn read_abi_symbolic_dynamic_byte_exprs_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    max_len: usize,
    reason: &'static str,
) -> Result<Vec<SymExpr>, SymbolicError> {
    Ok(read_abi_symbolic_dynamic_bytes_arg(cx, state, args_offset, index, max_len, reason)?
        .materialize(cx))
}

pub(crate) fn read_abi_dynamic_return_data_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    max_len: usize,
    reason: &'static str,
) -> Result<SymReturnData, SymbolicError> {
    let bytes =
        read_abi_symbolic_dynamic_bytes_arg(cx, state, args_offset, index, max_len, reason)?;
    Ok(SymReturnData::from_bytes(cx, bytes))
}

pub(crate) fn read_abi_symbolic_dynamic_bytes_array_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    max_array_len: usize,
    max_bytes_len: usize,
) -> Result<Vec<SymReturnData>, SymbolicError> {
    let offset = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
    let offset =
        state.expect_constrained_usize(cx, offset, "symbolic vm.mockCalls returns offset")?;
    let array_offset = args_offset
        .checked_add(offset)
        .ok_or(SymbolicError::Unsupported("symbolic vm.mockCalls returns offset"))?;
    let array_data_offset = array_offset
        .checked_add(32)
        .ok_or(SymbolicError::Unsupported("symbolic vm.mockCalls returns offset"))?;
    let len = state.memory.load_word(cx, array_offset)?;
    let len = state.expect_constrained_usize(cx, len, "symbolic vm.mockCalls returns length")?;
    if len > max_array_len {
        return Err(SymbolicError::Unsupported("symbolic vm.mockCalls returns length"));
    }

    let mut values = Vec::with_capacity(len);
    for value_idx in 0..len {
        let head_offset = array_offset
            .checked_add(32)
            .and_then(|offset| offset.checked_add(value_idx.saturating_mul(32)))
            .ok_or(SymbolicError::Unsupported("symbolic vm.mockCalls returns element offset"))?;
        let value_offset = state.memory.load_word(cx, head_offset)?;
        let value_offset = state.expect_constrained_usize(
            cx,
            value_offset,
            "symbolic vm.mockCalls returns element offset",
        )?;
        let len_offset = array_data_offset
            .checked_add(value_offset)
            .ok_or(SymbolicError::Unsupported("symbolic vm.mockCalls returns element offset"))?;
        let value_len = state.memory.load_word(cx, len_offset)?;
        let value_len = state.expect_constrained_usize(
            cx,
            value_len,
            "symbolic vm.mockCalls returns element length",
        )?;
        if value_len > max_bytes_len {
            return Err(SymbolicError::Unsupported("symbolic vm.mockCalls returns element length"));
        }
        let data_offset = len_offset
            .checked_add(32)
            .ok_or(SymbolicError::Unsupported("symbolic vm.mockCalls returns element offset"))?;
        let bytes = state.memory.read_bytes(cx, data_offset, value_len);
        values.push(SymReturnData::from_bytes(cx, bytes));
    }

    Ok(values)
}

pub(crate) fn read_abi_string_arg(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<String, SymbolicError> {
    String::from_utf8(read_abi_dynamic_bytes_arg(cx, memory, args_offset, index, reason)?)
        .map_err(|_| SymbolicError::Unsupported(reason))
}

pub(crate) fn decode_cheatcode_args(
    cx: &mut SymCx,
    state: &PathState,
    selector: [u8; 4],
    in_offset: usize,
    in_size: usize,
) -> Result<Vec<DynSolValue>, SymbolicError> {
    let data = state.memory.read_concrete(cx, in_offset + 4, in_size.saturating_sub(4))?;
    let value = DynSolType::Tuple(vm_params(selector))
        .abi_decode_sequence(&data)
        .map_err(|_| SymbolicError::Unsupported("symbolic cheatcode ABI decode"))?;
    let DynSolValue::Tuple(values) = value else {
        return Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode"));
    };
    Ok(values)
}

/// Returns the parameter types of a `Vm` cheatcode from its generated ABI signature.
pub(crate) fn vm_params(selector: [u8; 4]) -> Vec<DynSolType> {
    let signature = VmCalls::signature_by_selector(selector).unwrap_or_default();
    let params = signature.find('(').map_or("()", |start| &signature[start..]);
    match DynSolType::parse(params) {
        Ok(DynSolType::Tuple(params)) => params,
        _ => Vec::new(),
    }
}

pub(crate) const fn is_full_word_array_assertion(selector: [u8; 4]) -> bool {
    matches!(
        selector,
        assertEq_14Call::SELECTOR
            | assertEq_15Call::SELECTOR
            | assertEq_16Call::SELECTOR
            | assertEq_17Call::SELECTOR
            | assertEq_18Call::SELECTOR
            | assertEq_19Call::SELECTOR
            | assertEq_20Call::SELECTOR
            | assertEq_21Call::SELECTOR
            | assertEq_22Call::SELECTOR
            | assertEq_23Call::SELECTOR
            | assertNotEq_14Call::SELECTOR
            | assertNotEq_15Call::SELECTOR
            | assertNotEq_16Call::SELECTOR
            | assertNotEq_17Call::SELECTOR
            | assertNotEq_18Call::SELECTOR
            | assertNotEq_19Call::SELECTOR
            | assertNotEq_20Call::SELECTOR
            | assertNotEq_21Call::SELECTOR
            | assertNotEq_22Call::SELECTOR
            | assertNotEq_23Call::SELECTOR
    )
}

pub(crate) fn dyn_string(value: &DynSolValue) -> Result<String, SymbolicError> {
    match value {
        DynSolValue::String(value) => Ok(value.clone()),
        _ => Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode")),
    }
}

pub(crate) fn dyn_bytes(value: &DynSolValue) -> Result<Vec<u8>, SymbolicError> {
    match value {
        DynSolValue::Bytes(value) => Ok(value.clone()),
        _ => Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode")),
    }
}

pub(crate) const fn dyn_bool(value: &DynSolValue) -> Result<bool, SymbolicError> {
    match value {
        DynSolValue::Bool(value) => Ok(*value),
        _ => Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode")),
    }
}

pub(crate) const fn dyn_address(value: &DynSolValue) -> Result<Address, SymbolicError> {
    match value {
        DynSolValue::Address(value) => Ok(*value),
        _ => Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode")),
    }
}

pub(crate) fn dyn_potential_revert(
    cx: &mut SymCx,
    value: &DynSolValue,
) -> Result<ExpectedRevert, SymbolicError> {
    let DynSolValue::Tuple(values) = value else {
        return Err(SymbolicError::Unsupported("symbolic vm.assumeNoRevert decode"));
    };
    let [reverter, partial_match, revert_data] = values.as_slice() else {
        return Err(SymbolicError::Unsupported("symbolic vm.assumeNoRevert decode"));
    };

    let reverter = dyn_address(reverter)?;
    let reverter = (!reverter.is_zero()).then(|| SymExpr::constant(cx, address_word(reverter)));
    let revert_data = SymBytes::concrete(cx, dyn_bytes(revert_data)?);
    let data = if dyn_bool(partial_match)? {
        ExpectedRevertData::Prefix(revert_data)
    } else {
        ExpectedRevertData::Exact(revert_data)
    };
    Ok(ExpectedRevert::new(data, reverter, 1))
}

pub(crate) fn dyn_potential_reverts(
    cx: &mut SymCx,
    value: &DynSolValue,
) -> Result<Vec<ExpectedRevert>, SymbolicError> {
    let DynSolValue::Array(values) = value else {
        return Err(SymbolicError::Unsupported("symbolic vm.assumeNoRevert decode"));
    };
    values.iter().map(|value| dyn_potential_revert(cx, value)).collect()
}

pub(crate) fn dyn_address_array(value: &DynSolValue) -> Result<Vec<Address>, SymbolicError> {
    let DynSolValue::Array(values) = value else {
        return Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode"));
    };
    values.iter().map(dyn_address).collect()
}

pub(crate) fn dyn_bytes32_array(value: &DynSolValue) -> Result<Vec<B256>, SymbolicError> {
    let DynSolValue::Array(values) = value else {
        return Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode"));
    };
    values
        .iter()
        .map(|value| match value {
            DynSolValue::FixedBytes(bytes, 32) => Ok(*bytes),
            _ => Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode")),
        })
        .collect()
}

pub(crate) fn dyn_string_array(value: &DynSolValue) -> Result<Vec<String>, SymbolicError> {
    let DynSolValue::Array(values) = value else {
        return Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode"));
    };
    values.iter().map(dyn_string).collect()
}

pub(crate) fn parse_env_array(
    value: &str,
    delimiter: &str,
    ty: &DynSolType,
) -> Result<DynSolValue, SymbolicError> {
    // Like Forge, elements are trimmed and only an empty (or whitespace-only) variable gives an
    // empty array.
    if value.trim().is_empty() {
        return Ok(DynSolValue::Array(Vec::new()));
    }
    value
        .split(delimiter)
        .map(str::trim)
        .map(|value| parse_env_value(value, ty))
        .collect::<Result<Vec<_>, _>>()
        .map(DynSolValue::Array)
}

pub(crate) fn parse_env_value(value: &str, ty: &DynSolType) -> Result<DynSolValue, SymbolicError> {
    // Forge's env cheatcodes use the same parser.
    parse_value(value, ty).map_err(|_| SymbolicError::Unsupported("symbolic env parse"))
}

/// Reads an environment variable like Forge's `envOr` cheatcodes: `None` only when it is not
/// set, and an error when it is not valid unicode.
pub(crate) fn env_var(name: &str) -> Result<Option<String>, SymbolicError> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(SymbolicError::Unsupported("symbolic env var not unicode"))
        }
    }
}

pub(crate) fn private_key_signer(private_key: U256) -> Result<PrivateKeySigner, SymbolicError> {
    private_key_from_u256(private_key)
        .map_err(|_| SymbolicError::Unsupported("symbolic private key parse"))
}

/// Returns the address of `private_key` and records its public key as the preimage of the hash
/// the address is cut from, so the address compares with other hashed addresses.
pub(crate) fn private_key_address(
    cx: &mut SymCx,
    private_key: U256,
) -> Result<Address, SymbolicError> {
    Ok(signer_address(cx, &private_key_signer(private_key)?))
}

/// Returns the address of `signer` and records its public key as the preimage of the hash the
/// address is cut from, so the address compares with other hashed addresses.
pub(crate) fn signer_address(cx: &mut SymCx, signer: &PrivateKeySigner) -> Address {
    let public_key = signer.public_key();
    let hash = keccak256(public_key);
    let bytes = public_key.iter().map(|&byte| SymExpr::constant(cx, U256::from(byte))).collect();
    cx.record_concrete_keccak_preimage(hash.into(), bytes);
    Address::from_word(hash)
}

pub(crate) fn sign_hash_words(
    cx: &mut SymCx,
    private_key: U256,
    digest: U256,
) -> Result<Vec<SymExpr>, SymbolicError> {
    let signer = private_key_signer(private_key)?;
    let digest = B256::from(digest);
    let sig = signer
        .sign_hash_sync(&digest)
        .map_err(|_| SymbolicError::Unsupported("symbolic vm.sign"))?;
    Ok(vec![
        SymExpr::constant(cx, U256::from(sig.v_byte())),
        SymExpr::constant(cx, sig.r()),
        SymExpr::constant(cx, sig.s()),
    ])
}

pub(crate) fn sign_compact_hash_words(
    cx: &mut SymCx,
    private_key: U256,
    digest: U256,
) -> Result<Vec<SymExpr>, SymbolicError> {
    let signer = private_key_signer(private_key)?;
    let digest = B256::from(digest);
    let sig = signer
        .sign_hash_sync(&digest)
        .map_err(|_| SymbolicError::Unsupported("symbolic vm.signCompact"))?;
    Ok(sig
        .as_erc2098()
        .as_chunks::<32>()
        .0
        .iter()
        .map(|word| SymExpr::constant(cx, U256::from_be_bytes(*word)))
        .collect())
}

pub(crate) fn derive_private_key<W: Wordlist>(
    mnemonic: &str,
    path: &str,
    index: u32,
) -> Result<U256, SymbolicError> {
    foundry_common::wallet::derive_private_key::<W>(mnemonic, path, index)
        .map_err(|_| SymbolicError::Unsupported("symbolic vm.deriveKey"))
}

pub(crate) fn derive_private_key_with_language(
    mnemonic: &str,
    path: &str,
    index: u32,
    language: &str,
) -> Result<U256, SymbolicError> {
    foundry_common::wallet::derive_private_key_with_language(mnemonic, path, index, language)
        .map_err(|_| SymbolicError::Unsupported("symbolic vm.deriveKey language"))
}

pub(crate) fn artifact_json_path(path: &str) -> PathBuf {
    if path.ends_with(".json") {
        return PathBuf::from(path);
    }

    let mut parts = path.split(':');
    let first = parts.next().unwrap_or_default();
    let second = parts.next();

    if first.contains('.') {
        let file = Path::new(first);
        let contract = second
            .map(str::to_string)
            .or_else(|| file.file_stem().map(|stem| stem.to_string_lossy().to_string()))
            .unwrap_or_else(|| first.to_string());
        PathBuf::from("out").join(first).join(format!("{contract}.json"))
    } else {
        let contract = first;
        PathBuf::from("out").join(format!("{contract}.sol")).join(format!("{contract}.json"))
    }
}

/// Returns fallback paths for symbolic artifact lookup.
pub(crate) fn artifact_json_fallback_paths(path: &str) -> Vec<PathBuf> {
    if path.ends_with(".json") {
        return Vec::new();
    }

    let mut parts = path.split(':');
    let first = parts.next().unwrap_or_default();
    let second = parts.next();
    let Some(file_name) = first.rsplit(['/', '\\']).find(|part| !part.is_empty()) else {
        return Vec::new();
    };

    if !first.contains('/') && !first.contains('\\') {
        return Vec::new();
    }

    let contract = second.map(str::to_string).unwrap_or_else(|| {
        file_name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(file_name).to_string()
    });
    vec![PathBuf::from("out").join(file_name).join(format!("{contract}.json"))]
}

pub(crate) fn artifact_code(path: &str, deployed: bool) -> Result<Vec<u8>, SymbolicError> {
    let mut data = None;
    for path in std::iter::once(artifact_json_path(path)).chain(artifact_json_fallback_paths(path))
    {
        if let Ok(contents) = std::fs::read_to_string(path) {
            data = Some(contents);
            break;
        }
    }
    let data = data.ok_or(SymbolicError::Unsupported("symbolic vm.getCode artifact"))?;
    let artifact: serde_json::Value = serde_json::from_str(&data)
        .map_err(|_| SymbolicError::Unsupported("symbolic vm.getCode artifact"))?;
    let key = if deployed { "deployedBytecode" } else { "bytecode" };
    let object = artifact
        .get(key)
        .and_then(|value| value.get("object").or(Some(value)))
        .and_then(serde_json::Value::as_str)
        .ok_or(SymbolicError::Unsupported("symbolic vm.getCode artifact"))?;
    hex::decode(object).map_err(|_| SymbolicError::Unsupported("symbolic vm.getCode artifact"))
}
