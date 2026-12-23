//! Implementations of [`String`](spec::Group::String) cheatcodes.

use crate::{Cheatcode, Result, Vm::*};
use alloy_dyn_abi::{DynSolType, DynSolValue};
use alloy_primitives::{U256, hex};
use alloy_sol_types::SolValue;

// address
impl Cheatcode for toString_0Call {
    fn apply_context_free(&self) -> Result {
        let Self { value } = self;
        Ok(value.to_string().abi_encode())
    }
}

// bytes
impl Cheatcode for toString_1Call {
    fn apply_context_free(&self) -> Result {
        let Self { value } = self;
        Ok(value.to_string().abi_encode())
    }
}

// bytes32
impl Cheatcode for toString_2Call {
    fn apply_context_free(&self) -> Result {
        let Self { value } = self;
        Ok(value.to_string().abi_encode())
    }
}

// bool
impl Cheatcode for toString_3Call {
    fn apply_context_free(&self) -> Result {
        let Self { value } = self;
        Ok(value.to_string().abi_encode())
    }
}

// uint256
impl Cheatcode for toString_4Call {
    fn apply_context_free(&self) -> Result {
        let Self { value } = self;
        Ok(value.to_string().abi_encode())
    }
}

// int256
impl Cheatcode for toString_5Call {
    fn apply_context_free(&self) -> Result {
        let Self { value } = self;
        Ok(value.to_string().abi_encode())
    }
}

impl Cheatcode for parseBytesCall {
    fn apply_context_free(&self) -> Result {
        let Self { stringifiedValue } = self;
        parse(stringifiedValue, &DynSolType::Bytes)
    }
}

impl Cheatcode for parseAddressCall {
    fn apply_context_free(&self) -> Result {
        let Self { stringifiedValue } = self;
        parse(stringifiedValue, &DynSolType::Address)
    }
}

impl Cheatcode for parseUintCall {
    fn apply_context_free(&self) -> Result {
        let Self { stringifiedValue } = self;
        parse(stringifiedValue, &DynSolType::Uint(256))
    }
}

impl Cheatcode for parseIntCall {
    fn apply_context_free(&self) -> Result {
        let Self { stringifiedValue } = self;
        parse(stringifiedValue, &DynSolType::Int(256))
    }
}

impl Cheatcode for parseBytes32Call {
    fn apply_context_free(&self) -> Result {
        let Self { stringifiedValue } = self;
        parse(stringifiedValue, &DynSolType::FixedBytes(32))
    }
}

impl Cheatcode for parseBoolCall {
    fn apply_context_free(&self) -> Result {
        let Self { stringifiedValue } = self;
        parse(stringifiedValue, &DynSolType::Bool)
    }
}

impl Cheatcode for toLowercaseCall {
    fn apply_context_free(&self) -> Result {
        let Self { input } = self;
        Ok(input.to_lowercase().abi_encode())
    }
}

impl Cheatcode for toUppercaseCall {
    fn apply_context_free(&self) -> Result {
        let Self { input } = self;
        Ok(input.to_uppercase().abi_encode())
    }
}

impl Cheatcode for trimCall {
    fn apply_context_free(&self) -> Result {
        let Self { input } = self;
        Ok(input.trim().abi_encode())
    }
}

impl Cheatcode for replaceCall {
    fn apply_context_free(&self) -> Result {
        let Self { input, from, to } = self;
        Ok(input.replace(from, to).abi_encode())
    }
}

impl Cheatcode for splitCall {
    fn apply_context_free(&self) -> Result {
        let Self { input, delimiter } = self;
        let parts: Vec<&str> = input.split(delimiter).collect();
        Ok(parts.abi_encode())
    }
}

impl Cheatcode for indexOfCall {
    fn apply_context_free(&self) -> Result {
        let Self { input, key } = self;
        Ok(input.find(key).map(U256::from).unwrap_or(U256::MAX).abi_encode())
    }
}

impl Cheatcode for containsCall {
    fn apply_context_free(&self) -> Result {
        let Self { subject, search } = self;
        Ok(subject.contains(search).abi_encode())
    }
}

pub(super) fn parse(s: &str, ty: &DynSolType) -> Result {
    parse_value(s, ty).map(|v| v.abi_encode())
}

pub(super) fn parse_array<I, S>(values: I, ty: &DynSolType) -> Result
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    values
        .into_iter()
        .map(|s| parse_value(s.as_ref(), ty))
        .collect::<Result<Vec<_>, _>>()
        .map(|vec| DynSolValue::Array(vec).abi_encode())
}

/// Parses `s` as `ty` like the `vm.parse*` cheatcodes, with Forge's lenient fallbacks and error
/// message.
pub fn parse_value(s: &str, ty: &DynSolType) -> Result<DynSolValue> {
    match ty.coerce_str(s) {
        Ok(value) => Ok(value),
        Err(e) => match parse_value_fallback(s, ty) {
            Some(Ok(value)) => Ok(value),
            Some(Err(e2)) => Err(fmt_err!("failed parsing {s:?} as type `{ty}`: {e2}")),
            None => Err(fmt_err!("failed parsing {s:?} as type `{ty}`: {e}")),
        },
    }
}

// More lenient parsers than `coerce_str`.
fn parse_value_fallback(s: &str, ty: &DynSolType) -> Option<Result<DynSolValue, &'static str>> {
    match ty {
        DynSolType::Bool => {
            let b = match s {
                "1" => true,
                "0" => false,
                s if s.eq_ignore_ascii_case("true") => true,
                s if s.eq_ignore_ascii_case("false") => false,
                _ => return None,
            };
            return Some(Ok(DynSolValue::Bool(b)));
        }
        // Only a hex letter makes a number look like hex: digit-only input that failed is a
        // decimal number, and the parser's own error (e.g. too large) says why.
        DynSolType::Int(_) | DynSolType::Uint(_)
            if !s.starts_with("0x")
                && hex::check_raw(s)
                && s.bytes().any(|b| b.is_ascii_alphabetic()) =>
        {
            return Some(Err("missing hex prefix (\"0x\") for hex string"));
        }
        // The parser takes hex without "0x" except for an empty string, so adding the prefix only
        // helps an empty `bytes` value; any other failure keeps the parser's own error.
        DynSolType::Bytes if s.is_empty() => {
            return Some(Err("missing hex prefix (\"0x\") for hex string"));
        }
        _ => {}
    }
    None
}
