use alloy_sol_types::{SolError, SolType, sol_data};
use foundry_cheatcodes_spec::Vm::{self, *};
use foundry_common::wallet::private_key_from_u256;
use foundry_evm::inspectors::cheatcodes::get_artifact_code;

use super::*;

/// The opaque function that gives `r` of a signature that `vm.sign` makes of a symbolic digest.
const SIGNATURE_R: &str = "sign_r";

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
        | setArbitraryStorage_0Call::SELECTOR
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
        | assertEq_24Call::SELECTOR
        | assertEq_25Call::SELECTOR
        | assertEq_26Call::SELECTOR
        | assertEq_27Call::SELECTOR
        | assertNotEq_24Call::SELECTOR
        | assertNotEq_25Call::SELECTOR
        | assertNotEq_26Call::SELECTOR
        | assertNotEq_27Call::SELECTOR
        | randomUint_1Call::SELECTOR
        | registerSloadHookCall::SELECTOR
        | registerSstoreHookCall::SELECTOR
        | setArbitraryStorage_1Call::SELECTOR => Some(abi_static_input_size(2)),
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
        _ if is_full_word_array_assertion(selector) => Some(abi_static_input_size(2)),
        _ => None,
    }
}

pub(crate) fn symbolic_vm_cheatcode_min_input_size(selector: [u8; 4]) -> Option<usize> {
    SymbolicVmCheatcode::from_selector(selector)
        .map(|cheatcode| abi_static_input_size(cheatcode.min_input_words()))
}

/// Returns whether `selector` draws a random value, which the engine treats as an arbitrary one.
pub(crate) const fn is_random_cheatcode(selector: [u8; 4]) -> bool {
    matches!(
        selector,
        randomUint_0Call::SELECTOR
            | randomUint_1Call::SELECTOR
            | randomUint_2Call::SELECTOR
            | randomInt_0Call::SELECTOR
            | randomInt_1Call::SELECTOR
            | randomAddressCall::SELECTOR
            | randomBoolCall::SELECTOR
            | randomBytesCall::SELECTOR
            | randomBytes4Call::SELECTOR
            | randomBytes8Call::SELECTOR
    )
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
    let padded_len = 64 + bytes.len().next_multiple_of(32);
    let mut out = SymExpr::constant(cx, U256::from(32)).into_byte_exprs(cx);
    out.extend(len.into_byte_exprs(cx));
    out.extend(bytes);
    out.resize_with(padded_len, || SymExpr::zero(cx));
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
                        SymbolicAbiValue::Address { word: emitter },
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
    state: &PathState,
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

        const LEN_REASON: &str = "symbolic vm.getRecordedLogsJson data length";
        let len = data_len.as_usize_or(LEN_REASON)?;
        if len > data.len() {
            return Err(SymbolicError::Unsupported(LEN_REASON));
        }
        for idx in 0..len {
            let byte = data.byte(cx, idx);
            push_hex_byte(cx, &mut bytes, byte);
        }

        let emitter = state
            .constrained_word(cx, &emitter)
            .ok_or(SymbolicError::Unsupported("symbolic vm.getRecordedLogsJson emitter"))?;
        push_ascii(cx, &mut bytes, "\",\"emitter\":\"");
        push_ascii(cx, &mut bytes, &word_to_address(emitter).to_string());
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
    state.record_cheatcode_revert(cx, CHEATCODE_ADDRESS);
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
        let shift = SymExpr::constant(cx, U256::from(4));
        let mask = SymExpr::constant(cx, U256::from(0x0f));
        (
            SymExpr::binop(cx, SymBinOp::Shr, byte.clone(), shift),
            SymExpr::binop(cx, SymBinOp::And, byte, mask),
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

/// Reads an address argument as a word, pinned to its constant when path constraints force one, or
/// to the symbolic address of the contract that the run created there.
pub(crate) fn read_abi_address_word_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
) -> Result<SymExpr, SymbolicError> {
    let word = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
    if let Some(created) = state.created_contract_word(cx, &word) {
        return Ok(created);
    }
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

/// Reads a concrete address argument as the account that is there, which may be a contract that the
/// run created at a symbolic address. Records a split while the path leaves that open.
pub(crate) fn read_abi_account_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<Address, SymbolicError> {
    let address = read_abi_address_arg(cx, &state.memory, args_offset, index, reason)?;
    let word = SymExpr::constant(cx, address_word(address));
    Ok(state.account_at(cx, &word).unwrap_or(address))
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

pub(crate) fn read_abi_uint_arg<T: TryFrom<U256>>(
    cx: &mut SymCx,
    memory: &SymMemory,
    args_offset: usize,
    index: usize,
    reason: &'static str,
) -> Result<T, SymbolicError> {
    let value = read_abi_concrete_word_arg(cx, memory, args_offset, index, reason)?;
    T::try_from(value).map_err(|_| SymbolicError::Unsupported(reason))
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

pub(crate) fn read_abi_symbolic_dynamic_bytes_array_arg(
    cx: &mut SymCx,
    state: &PathState,
    args_offset: usize,
    index: usize,
    max_array_len: usize,
    max_bytes_len: usize,
) -> Result<Vec<SymReturnData>, SymbolicError> {
    const OFFSET: &str = "symbolic vm.mockCalls returns offset";
    const LENGTH: &str = "symbolic vm.mockCalls returns length";
    const ELEMENT_OFFSET: &str = "symbolic vm.mockCalls returns element offset";
    const ELEMENT_LENGTH: &str = "symbolic vm.mockCalls returns element length";
    let offset = read_abi_word_arg(cx, &state.memory, args_offset, index)?;
    let offset = state.expect_constrained_usize(cx, offset, OFFSET)?;
    let array_offset = args_offset.checked_add(offset).ok_or(SymbolicError::Unsupported(OFFSET))?;
    let array_data_offset =
        array_offset.checked_add(32).ok_or(SymbolicError::Unsupported(OFFSET))?;
    let len = state.memory.load_word(cx, array_offset)?;
    let len = state.expect_constrained_usize(cx, len, LENGTH)?;
    if len > max_array_len {
        return Err(SymbolicError::Unsupported(LENGTH));
    }

    (0..len)
        .map(|value_idx| {
            let head_offset = array_data_offset
                .checked_add(value_idx.saturating_mul(32))
                .ok_or(SymbolicError::Unsupported(ELEMENT_OFFSET))?;
            let value_offset = state.memory.load_word(cx, head_offset)?;
            let value_offset = state.expect_constrained_usize(cx, value_offset, ELEMENT_OFFSET)?;
            let len_offset = array_data_offset
                .checked_add(value_offset)
                .ok_or(SymbolicError::Unsupported(ELEMENT_OFFSET))?;
            let value_len = state.memory.load_word(cx, len_offset)?;
            let value_len = state.expect_constrained_usize(cx, value_len, ELEMENT_LENGTH)?;
            if value_len > max_bytes_len {
                return Err(SymbolicError::Unsupported(ELEMENT_LENGTH));
            }
            let data_offset =
                len_offset.checked_add(32).ok_or(SymbolicError::Unsupported(ELEMENT_OFFSET))?;
            let bytes = state.memory.read_bytes(cx, data_offset, value_len);
            Ok(SymReturnData::from_bytes(cx, bytes))
        })
        .collect()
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

/// Decodes an array value with `element` decoding each of its elements.
pub(crate) fn dyn_array<T>(
    value: &DynSolValue,
    element: impl FnMut(&DynSolValue) -> Result<T, SymbolicError>,
) -> Result<Vec<T>, SymbolicError> {
    let DynSolValue::Array(values) = value else {
        return Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode"));
    };
    values.iter().map(element).collect()
}

pub(crate) const fn dyn_bytes32(value: &DynSolValue) -> Result<B256, SymbolicError> {
    match value {
        DynSolValue::FixedBytes(bytes, 32) => Ok(*bytes),
        _ => Err(SymbolicError::Unsupported("symbolic cheatcode ABI decode")),
    }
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

/// Signs `digest` like `vm.sign`, or like `vm.signCompact` in its EIP-2098 form when `compact`.
pub(crate) fn sign_hash_words(
    cx: &mut SymCx,
    private_key: U256,
    digest: U256,
    compact: bool,
) -> Result<Vec<SymExpr>, SymbolicError> {
    let reason = if compact { "symbolic vm.signCompact" } else { "symbolic vm.sign" };
    let signer = private_key_signer(private_key)?;
    let sig = signer
        .sign_hash_sync(&B256::from(digest))
        .map_err(|_| SymbolicError::Unsupported(reason))?;
    let words = if compact {
        sig.as_erc2098().as_chunks::<32>().0.iter().map(|word| U256::from_be_bytes(*word)).collect()
    } else {
        vec![U256::from(sig.v_byte()), sig.r(), sig.s()]
    };
    Ok(words.into_iter().map(|word| SymExpr::constant(cx, word)).collect())
}

/// Signs a symbolic `digest` like [`sign_hash_words`]. Foundry's signatures are deterministic, so
/// each part is an opaque function of the key and the digest. Also returns the constraints that
/// hold for every signature.
pub(crate) fn sign_symbolic_hash_words(
    cx: &mut SymCx,
    private_key: U256,
    digest: &SymExpr,
    compact: bool,
) -> Result<(Vec<SymExpr>, Vec<SymBoolExpr>), SymbolicError> {
    private_key_signer(private_key)?;
    let [v, r, s] = symbolic_signature(cx, private_key, digest);
    let half_order = SECP256K1_ORDER >> 1;
    let constraints = vec![
        r.clone().nonzero_bool(cx),
        SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &r, SECP256K1_ORDER),
        s.clone().nonzero_bool(cx),
        SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &s, half_order),
    ];
    let words = if compact {
        // EIP-2098 puts the parity into the highest bit of `s`.
        let odd = SymBoolExpr::eq_word_const(cx, &v, U256::from(28));
        let high_bit = SymExpr::constant(cx, U256::ONE << 255);
        let zero = SymExpr::zero(cx);
        let parity = SymExpr::ite(cx, odd, high_bit, zero);
        vec![r, SymExpr::binop(cx, SymBinOp::Or, s, parity)]
    } else {
        vec![v, r, s]
    };
    Ok((words, constraints))
}

/// Returns `v`, `r` and `s` of the signature of the symbolic `digest`.
fn symbolic_signature(cx: &mut SymCx, private_key: U256, digest: &SymExpr) -> [SymExpr; 3] {
    let mut input = SymExpr::constant(cx, private_key).into_byte_exprs(cx);
    input.extend(digest.clone().into_byte_exprs(cx));
    let [parity, r, s] = ["sign_v", SIGNATURE_R, "sign_s"].map(|part| {
        let identity = ExpressionDigests::identity(&input);
        let name = stable_symbol(cx, part, identity.as_slice());
        SymExpr::hash_symbol(cx, name, part, input.clone())
    });
    let odd = byte_word(cx, U256::from(31), parity).nonzero_bool(cx);
    let [v27, v28] = [27, 28].map(|v| SymExpr::constant(cx, U256::from(v)));
    [SymExpr::ite(cx, odd, v28, v27), r, s]
}

/// Returns the address that ECRECOVER gives for `input` when its `r` comes from a signature that
/// `vm.sign` made of a symbolic digest, and the condition that the rest of `input` is that digest
/// and signature. Nothing is known about any other input.
pub(crate) fn symbolic_signer(
    cx: &mut SymCx,
    input: &SymBytes,
) -> Result<Option<(SymBoolExpr, Address)>, SymbolicError> {
    let r = input.word_at(cx, 64);
    let SymExprKind::Hash { algorithm: SIGNATURE_R, bytes, .. } = r.kind() else {
        return Ok(None);
    };
    let signed = SymBytes::exprs(cx, bytes.to_vec());
    let private_key = signed.word_at(cx, 0).as_const_or("symbolic vm.sign")?;
    let digest = signed.word_at(cx, 32);
    let [v, _, s] = symbolic_signature(cx, private_key, &digest);
    let equal = [(0, digest), (32, v), (96, s)]
        .map(|(offset, expected)| {
            let word = input.word_at(cx, offset);
            SymBoolExpr::eq(cx, word, expected)
        })
        .to_vec();
    Ok(Some((SymBoolExpr::and(cx, equal), private_key_address(cx, private_key)?)))
}

/// Derives a private key like `vm.deriveKey`, from a mnemonic in `language` when given.
pub(crate) fn derive_private_key<W: Wordlist>(
    mnemonic: &str,
    path: &str,
    index: u32,
    language: Option<&str>,
) -> Result<U256, SymbolicError> {
    match language {
        Some(language) => foundry_common::wallet::derive_private_key_with_language(
            mnemonic, path, index, language,
        )
        .map_err(|_| SymbolicError::Unsupported("symbolic vm.deriveKey language")),
        None => foundry_common::wallet::derive_private_key::<W>(mnemonic, path, index)
            .map_err(|_| SymbolicError::Unsupported("symbolic vm.deriveKey")),
    }
}

/// Returns an artifact's creation or deployed bytecode, resolved like Forge's `vm.getCode`, or
/// the revert data with which the `vm.<name>` cheatcode fails when the lookup does.
pub(crate) fn artifact_code(
    cx: &mut SymCx,
    executor: &ExecutorView<'_>,
    name: &str,
    path: &str,
    deployed: bool,
) -> Result<Result<Vec<u8>, SymReturnData>, SymbolicError> {
    let cheatcodes =
        executor.cheatcodes.ok_or(SymbolicError::Unsupported("symbolic vm.getCode artifact"))?;
    Ok(get_artifact_code(cheatcodes, path, deployed)
        .map(|code| code.to_vec())
        .map_err(|err| error_string_return_data(cx, &format!("vm.{name}: {err}"))))
}
