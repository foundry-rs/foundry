//! Implementations of [`Json`](spec::Group::Json) cheatcodes.

use crate::{Cheatcode, CheatcodesCore, Result, Vm::*, string};
use alloy_dyn_abi::{DynSolType, DynSolValue, Resolver, eip712_parser::EncodeType};
use alloy_primitives::{Address, B256, I256, U256, hex};
use alloy_sol_types::SolValue;
use foundry_common::{fmt::StructDefinitions, fs};
use foundry_config::fs_permissions::FsAccessKind;
use serde_json::{Map, Value};
use std::{borrow::Cow, cell::RefCell, collections::BTreeSet, rc::Rc};

impl Cheatcode for keyExistsCall {
    fn apply_context_free(&self) -> Result {
        let Self { json, key } = self;
        check_json_key_exists(json, key)
    }
}

impl Cheatcode for keyExistsJsonCall {
    fn apply_context_free(&self) -> Result {
        let Self { json, key } = self;
        check_json_key_exists(json, key)
    }
}

impl Cheatcode for parseJson_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { json } = self;
        parse_json(json, "$", state.untyped_struct_defs())
    }
}

impl Cheatcode for parseJson_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { json, key } = self;
        parse_json(json, key, state.untyped_struct_defs())
    }
}

macro_rules! impl_parse_json {
    ($call:ident, $call_with_default:ident, $ty:expr) => {
        impl Cheatcode for $call {
            fn apply_context_free(&self) -> Result {
                let Self { json, key } = self;
                parse_json_coerce(json, key, &$ty)
            }
        }

        impl Cheatcode for $call_with_default {
            fn apply_context_free(&self) -> Result {
                let Self { json, key, defaultValue } = self;
                parse_json_coerce_default(json, key, &$ty, defaultValue)
            }
        }
    };
}

impl_parse_json!(parseJsonUint_0Call, parseJsonUint_1Call, DynSolType::Uint(256));
impl_parse_json!(
    parseJsonUintArray_0Call,
    parseJsonUintArray_1Call,
    DynSolType::Array(Box::new(DynSolType::Uint(256)))
);
impl_parse_json!(parseJsonInt_0Call, parseJsonInt_1Call, DynSolType::Int(256));
impl_parse_json!(
    parseJsonIntArray_0Call,
    parseJsonIntArray_1Call,
    DynSolType::Array(Box::new(DynSolType::Int(256)))
);
impl_parse_json!(parseJsonBool_0Call, parseJsonBool_1Call, DynSolType::Bool);
impl_parse_json!(
    parseJsonBoolArray_0Call,
    parseJsonBoolArray_1Call,
    DynSolType::Array(Box::new(DynSolType::Bool))
);
impl_parse_json!(parseJsonAddress_0Call, parseJsonAddress_1Call, DynSolType::Address);
impl_parse_json!(
    parseJsonAddressArray_0Call,
    parseJsonAddressArray_1Call,
    DynSolType::Array(Box::new(DynSolType::Address))
);
impl_parse_json!(parseJsonString_0Call, parseJsonString_1Call, DynSolType::String);
impl_parse_json!(
    parseJsonStringArray_0Call,
    parseJsonStringArray_1Call,
    DynSolType::Array(Box::new(DynSolType::String))
);

impl Cheatcode for parseJsonArrayLengthCall {
    fn apply_context_free(&self) -> Result {
        let Self { json, key } = self;
        parse_json_array_length(json, key)
    }
}

impl_parse_json!(parseJsonBytes_0Call, parseJsonBytes_1Call, DynSolType::Bytes);
impl_parse_json!(
    parseJsonBytesArray_0Call,
    parseJsonBytesArray_1Call,
    DynSolType::Array(Box::new(DynSolType::Bytes))
);
impl_parse_json!(parseJsonBytes32_0Call, parseJsonBytes32_1Call, DynSolType::FixedBytes(32));
impl_parse_json!(
    parseJsonBytes32Array_0Call,
    parseJsonBytes32Array_1Call,
    DynSolType::Array(Box::new(DynSolType::FixedBytes(32)))
);

impl Cheatcode for parseJsonType_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { json, typeDescription } = self;
        parse_json_coerce(json, "$", &resolve_type(typeDescription, state.struct_defs())?)
            .map(|v| v.abi_encode())
    }
}

impl Cheatcode for parseJsonType_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { json, key, typeDescription } = self;
        parse_json_coerce(json, key, &resolve_type(typeDescription, state.struct_defs())?)
            .map(|v| v.abi_encode())
    }
}

impl Cheatcode for parseJsonTypeArrayCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { json, key, typeDescription } = self;
        let ty = resolve_type(typeDescription, state.struct_defs())?;
        parse_json_coerce(json, key, &DynSolType::Array(Box::new(ty))).map(|v| v.abi_encode())
    }
}

impl Cheatcode for parseJsonKeysCall {
    fn apply_context_free(&self) -> Result {
        let Self { json, key } = self;
        parse_json_keys(json, key)
    }
}

impl Cheatcode for serializeJsonCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, value } = self;
        *state.serialized_jsons.entry(objectKey.into()).or_default() = serde_json::from_str(value)?;
        Ok(value.abi_encode())
    }
}

impl Cheatcode for serializeBool_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        serialize_json(state, objectKey, valueKey, (*value).into())
    }
}

impl Cheatcode for serializeUint_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        serialize_json(state, objectKey, valueKey, (*value).into())
    }
}

impl Cheatcode for serializeInt_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        serialize_json(state, objectKey, valueKey, (*value).into())
    }
}

impl Cheatcode for serializeAddress_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        serialize_json(state, objectKey, valueKey, (*value).into())
    }
}

impl Cheatcode for serializeBytes32_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        serialize_json(state, objectKey, valueKey, DynSolValue::FixedBytes(*value, 32))
    }
}

impl Cheatcode for serializeString_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        serialize_json(state, objectKey, valueKey, value.clone().into())
    }
}

impl Cheatcode for serializeBytes_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        serialize_json(state, objectKey, valueKey, value.to_vec().into())
    }
}

impl Cheatcode for serializeBool_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, values } = self;
        serialize_json(
            state,
            objectKey,
            valueKey,
            DynSolValue::Array(values.iter().copied().map(DynSolValue::Bool).collect()),
        )
    }
}

impl Cheatcode for serializeUint_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, values } = self;
        serialize_json(
            state,
            objectKey,
            valueKey,
            DynSolValue::Array(values.iter().map(|v| DynSolValue::Uint(*v, 256)).collect()),
        )
    }
}

impl Cheatcode for serializeInt_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, values } = self;
        serialize_json(
            state,
            objectKey,
            valueKey,
            DynSolValue::Array(values.iter().map(|v| DynSolValue::Int(*v, 256)).collect()),
        )
    }
}

impl Cheatcode for serializeAddress_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, values } = self;
        serialize_json(
            state,
            objectKey,
            valueKey,
            DynSolValue::Array(values.iter().copied().map(DynSolValue::Address).collect()),
        )
    }
}

impl Cheatcode for serializeBytes32_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, values } = self;
        serialize_json(
            state,
            objectKey,
            valueKey,
            DynSolValue::Array(values.iter().map(|v| DynSolValue::FixedBytes(*v, 32)).collect()),
        )
    }
}

impl Cheatcode for serializeString_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, values } = self;
        serialize_json(
            state,
            objectKey,
            valueKey,
            DynSolValue::Array(values.iter().cloned().map(DynSolValue::String).collect()),
        )
    }
}

impl Cheatcode for serializeBytes_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, values } = self;
        serialize_json(
            state,
            objectKey,
            valueKey,
            DynSolValue::Array(
                values.iter().cloned().map(Into::into).map(DynSolValue::Bytes).collect(),
            ),
        )
    }
}

impl Cheatcode for serializeJsonType_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { typeDescription, value } = self;
        let ty = resolve_type(typeDescription, state.struct_defs())?;
        let value = ty.abi_decode(value)?;
        let value =
            foundry_common::fmt::serialize_value_as_json(value, state.struct_defs(), false)?;
        Ok(value.to_string().abi_encode())
    }
}

impl Cheatcode for serializeJsonType_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, typeDescription, value } = self;
        let ty = resolve_type(typeDescription, state.struct_defs())?;
        let value = ty.abi_decode(value)?;
        serialize_json(state, objectKey, valueKey, value)
    }
}

impl Cheatcode for serializeUintToHexCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { objectKey, valueKey, value } = self;
        let hex = format!("0x{value:x}");
        serialize_json(state, objectKey, valueKey, hex.into())
    }
}

impl Cheatcode for writeJson_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { json, path } = self;
        let json_string = serde_json::to_string_pretty(&parse_json_or_string(json))?;
        super::fs::write_file(state, path.as_ref(), json_string.as_bytes())
    }
}

impl Cheatcode for writeJson_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { json: value, path, valueKey } = self;

        // Read, parse, and update the JSON object.
        // If the file doesn't exist, start with an empty JSON object so the file is created.
        let data_path = state.config.ensure_path_allowed(path, FsAccessKind::Read)?;
        let mut data = if data_path.exists() {
            let data_string = fs::locked_read_to_string(&data_path)?;
            parse_json_or_string(&data_string)
        } else {
            Value::Object(Default::default())
        };
        upsert_json_value(&mut data, value, valueKey)?;

        // Write the updated content back to the file
        let json_string = serde_json::to_string_pretty(&data)?;
        super::fs::write_file(state, path.as_ref(), json_string.as_bytes())
    }
}

pub(super) fn check_json_key_exists(json: &str, key: &str) -> Result {
    let json = parse_json_str(json)?;
    let values = select(&json, key)?;
    let exists = !values.is_empty();
    Ok(exists.abi_encode())
}

pub(super) fn parse_json(json: &str, path: &str, defs: Option<&StructDefinitions>) -> Result {
    let value = parse_json_str(json)?;
    let selected = select(&value, path)?;
    let sol = json_to_sol(defs, &selected)?;
    Ok(encode(sol))
}

pub(super) fn parse_json_coerce(json: &str, path: &str, ty: &DynSolType) -> Result {
    let json = parse_json_str(json)?;
    let [value] = select(&json, path)?[..] else {
        bail!("path {path:?} must return exactly one JSON value");
    };

    parse_json_as(value, ty).map(|v| v.abi_encode())
}

pub(super) fn parse_json_coerce_default<T: SolValue>(
    json: &str,
    path: &str,
    ty: &DynSolType,
    default: &T,
) -> Result {
    let json = parse_json_str(json)?;
    match select(&json, path)?.as_slice() {
        [] => Ok(default.abi_encode()),
        [value] => parse_json_as(value, ty).map(|value| value.abi_encode()),
        _ => bail!("path {path:?} must return exactly one JSON value"),
    }
}

/// Parses given [serde_json::Value] as a [DynSolValue].
pub fn parse_json_as(value: &Value, ty: &DynSolType) -> Result<DynSolValue> {
    let to_string = |v: &Value| {
        let mut s = v.to_string();
        s.retain(|c: char| c != '"');
        s
    };

    match (value, ty) {
        (Value::Array(array), ty) => parse_json_array(array, ty),
        (Value::Object(object), ty) => parse_json_map(object, ty),
        (Value::String(s), DynSolType::String) => Ok(DynSolValue::String(s.clone())),
        (Value::String(s), DynSolType::Uint(_) | DynSolType::Int(_)) => string::parse_value(s, ty),
        _ => string::parse_value(&to_string(value), ty),
    }
}

pub(super) fn parse_json_array(array: &[Value], ty: &DynSolType) -> Result<DynSolValue> {
    match ty {
        DynSolType::Tuple(types) => {
            ensure!(array.len() == types.len(), "array length mismatch");
            let values = array
                .iter()
                .zip(types)
                .map(|(e, ty)| parse_json_as(e, ty))
                .collect::<Result<Vec<_>>>()?;

            Ok(DynSolValue::Tuple(values))
        }
        DynSolType::Array(inner) => {
            let values =
                array.iter().map(|e| parse_json_as(e, inner)).collect::<Result<Vec<_>>>()?;
            Ok(DynSolValue::Array(values))
        }
        DynSolType::FixedArray(inner, len) => {
            ensure!(array.len() == *len, "array length mismatch");
            let values =
                array.iter().map(|e| parse_json_as(e, inner)).collect::<Result<Vec<_>>>()?;
            Ok(DynSolValue::FixedArray(values))
        }
        _ => bail!("expected {ty}, found array"),
    }
}

pub(super) fn parse_json_map(map: &Map<String, Value>, ty: &DynSolType) -> Result<DynSolValue> {
    let Some((name, fields, types)) = ty.as_custom_struct() else {
        bail!("expected {ty}, found JSON object");
    };

    let mut values = Vec::with_capacity(fields.len());
    for (field, ty) in fields.iter().zip(types.iter()) {
        let Some(value) = map.get(field) else { bail!("field {field:?} not found in JSON object") };
        values.push(parse_json_as(value, ty)?);
    }

    Ok(DynSolValue::CustomStruct {
        name: name.to_string(),
        prop_names: fields.to_vec(),
        tuple: values,
    })
}

pub(super) fn parse_json_keys(json: &str, key: &str) -> Result {
    let json = parse_json_str(json)?;
    let values = select(&json, key)?;
    let [value] = values[..] else {
        bail!("key {key:?} must return exactly one JSON object");
    };
    let Value::Object(object) = value else {
        bail!("JSON value at {key:?} is not an object");
    };
    let keys = object.keys().collect::<Vec<_>>();
    Ok(keys.abi_encode())
}

pub(super) fn parse_json_array_length(json: &str, key: &str) -> Result {
    let json = parse_json_str(json)?;
    let values = select(&json, key)?;
    let [value] = values[..] else {
        bail!("key {key:?} must return exactly one JSON array");
    };
    let Value::Array(array) = value else {
        bail!("JSON value at {key:?} is not an array");
    };
    Ok(U256::from(array.len()).abi_encode())
}

fn parse_json_str(json: &str) -> Result<Rc<Value>> {
    thread_local! {
        static PARSED: ParsedDocuments<Value> = const { ParsedDocuments::new() };
    }
    PARSED.with(|parsed| {
        parsed.get_or_parse(json, |json| {
            let json = strip_json_comments(json)?;
            serde_json::from_str(&json).map_err(|e| fmt_err!("failed parsing JSON: {e}"))
        })
    })
}

/// The documents that a thread parsed last, the latest one last.
///
/// The cheatcodes take the source of a document with each path they read, so a test that reads the
/// values of a document one by one would otherwise parse it for each of them.
pub(super) struct ParsedDocuments<T>(RefCell<Vec<(Box<str>, Rc<T>)>>);

impl<T> ParsedDocuments<T> {
    /// The number of documents to keep.
    const CAPACITY: usize = 4;

    /// The total length of the sources to keep. Parsed documents can be many times larger, and each
    /// thread keeps its own.
    const MAX_LEN: usize = 4 * 1024 * 1024;

    pub(super) const fn new() -> Self {
        Self(RefCell::new(Vec::new()))
    }

    /// Returns the document that `parse` returns for `source`. Errors are not kept.
    pub(super) fn get_or_parse(
        &self,
        source: &str,
        parse: impl FnOnce(&str) -> Result<T>,
    ) -> Result<Rc<T>> {
        let mut documents = self.0.borrow_mut();
        if let Some(index) = documents.iter().position(|(kept, _)| **kept == *source) {
            documents[index..].rotate_left(1);
        } else {
            let document = Rc::new(parse(source)?);
            if source.len() > Self::MAX_LEN {
                return Ok(document);
            }
            while documents.len() == Self::CAPACITY
                || documents.iter().map(|(kept, _)| kept.len()).sum::<usize>() + source.len()
                    > Self::MAX_LEN
            {
                documents.remove(0);
            }
            documents.push((source.into(), document));
        }
        Ok(Rc::clone(&documents.last().expect("a document was kept").1))
    }
}

fn strip_json_comments(json: &str) -> Result<Cow<'_, str>> {
    let bytes = json.as_bytes();
    let mut stripped = None;
    let mut index = 0;
    let mut in_string = false;

    while index < bytes.len() {
        if in_string {
            match bytes[index] {
                b'\\' => index += 2,
                b'"' => {
                    in_string = false;
                    index += 1;
                }
                _ => index += 1,
            }
            continue;
        }

        match (bytes[index], bytes.get(index + 1)) {
            (b'"', _) => {
                in_string = true;
                index += 1;
            }
            (b'/', Some(b'/')) => {
                let stripped = stripped.get_or_insert_with(|| bytes.to_vec());
                while index < bytes.len() && !matches!(bytes[index], b'\r' | b'\n') {
                    stripped[index] = b' ';
                    index += 1;
                }
            }
            (b'/', Some(b'*')) => {
                let stripped = stripped.get_or_insert_with(|| bytes.to_vec());
                stripped[index] = b' ';
                stripped[index + 1] = b' ';
                index += 2;

                let mut closed = false;
                while index < bytes.len() {
                    if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                        stripped[index] = b' ';
                        stripped[index + 1] = b' ';
                        index += 2;
                        closed = true;
                        break;
                    }
                    if !matches!(bytes[index], b'\r' | b'\n') {
                        stripped[index] = b' ';
                    }
                    index += 1;
                }
                ensure!(closed, "failed parsing JSON: unterminated block comment");
            }
            _ => index += 1,
        }
    }

    Ok(match stripped {
        Some(stripped) => {
            String::from_utf8(stripped).expect("comment stripping preserves valid UTF-8").into()
        }
        None => json.into(),
    })
}

fn json_to_sol(defs: Option<&StructDefinitions>, json: &[&Value]) -> Result<Vec<DynSolValue>> {
    json.iter().map(|value| json_value_to_token(value, defs)).collect()
}

fn select<'a>(value: &'a Value, mut path: &str) -> Result<Vec<&'a Value>> {
    // Handle the special case of the root key
    if path == "." {
        path = "$";
    }
    // format error with debug string because json_path errors may contain newlines
    jsonpath_lib::select(value, &canonicalize_json_path(path))
        .map_err(|e| fmt_err!("failed selecting from JSON: {:?}", e.to_string()))
}

fn encode(values: Vec<DynSolValue>) -> Vec<u8> {
    // Double `abi_encode` is intentional
    let bytes = match &values[..] {
        [] => Vec::new(),
        [one] => one.abi_encode(),
        _ => DynSolValue::Array(values).abi_encode(),
    };
    bytes.abi_encode()
}

/// Canonicalize a json path key to always start from the root of the document.
/// Read more about json path syntax: <https://goessner.net/articles/JsonPath/>
pub(super) fn canonicalize_json_path(path: &str) -> Cow<'_, str> {
    if path.starts_with('$') { path.into() } else { format!("${path}").into() }
}

/// Converts a JSON [`Value`] to a [`DynSolValue`] by trying to guess encoded type. For safer
/// decoding, use [`parse_json_as`].
///
/// The function is designed to run recursively, so that in case of an object
/// it will call itself to convert each of it's value and encode the whole as a
/// Tuple
#[instrument(target = "cheatcodes", level = "trace", ret)]
pub(super) fn json_value_to_token(
    value: &Value,
    defs: Option<&StructDefinitions>,
) -> Result<DynSolValue> {
    _json_value_to_token(value, defs.unwrap_or(&StructDefinitions::default()))
}

fn _json_value_to_token(value: &Value, defs: &StructDefinitions) -> Result<DynSolValue> {
    match value {
        Value::Null => Ok(DynSolValue::FixedBytes(B256::ZERO, 32)),
        Value::Bool(boolean) => Ok(DynSolValue::Bool(*boolean)),
        Value::Array(array) => array
            .iter()
            .map(|v| _json_value_to_token(v, defs))
            .collect::<Result<_>>()
            .map(DynSolValue::Array),
        Value::Object(map) => {
            // Try to find a struct definition that matches the object keys.
            let keys: BTreeSet<_> = map.keys().map(|s| s.as_str()).collect();
            let matching_defs = defs
                .values()
                .filter(|fields| {
                    fields.len() == keys.len()
                        && fields.iter().map(|(name, _)| name.as_str()).collect::<BTreeSet<_>>()
                            == keys
                })
                .collect::<Vec<_>>();

            if let Some(fields) = matching_defs.first() {
                // Found a struct with matching field names, use the order from the definition.
                fields
                    .iter()
                    .map(|(name, type_description)| {
                        // unwrap is safe because we know the key exists.
                        let value = map.get(name).unwrap();
                        let unambiguous = matching_defs.iter().all(|fields| {
                            fields
                                .iter()
                                .find(|(field, _)| field == name)
                                .is_some_and(|(_, ty)| ty == type_description)
                        });
                        if unambiguous
                            && let Some(parsed) = parse_fixed_array(value, type_description, defs)
                        {
                            parsed
                        } else {
                            _json_value_to_token(value, defs)
                        }
                    })
                    .collect::<Result<_>>()
                    .map(DynSolValue::Tuple)
            } else {
                // Fallback to alphabetical sorting if no matching struct is found.
                // See: [#3647](https://github.com/foundry-rs/foundry/pull/3647)
                keys.iter()
                    .map(|key| _json_value_to_token(&map[*key], defs))
                    .collect::<Result<_>>()
                    .map(DynSolValue::Tuple)
            }
        }
        Value::Number(number) => {
            if let Some(f) = number.as_f64() {
                // Check if the number has decimal digits because the EVM does not support floating
                // point math
                if f.fract() == 0.0 {
                    // Use the string representation of the `serde_json` Number type instead of
                    // calling f.to_string(), because some numbers are wrongly rounded up after
                    // being convented to f64.
                    // Example: 18446744073709551615 becomes 18446744073709552000 after parsing it
                    // to f64.
                    let s = number.to_string();

                    // Coerced to scientific notation, so short-circuit to using fallback.
                    // This will not have a problem with hex numbers, as for parsing these
                    // We'd need to prefix this with 0x.
                    // See also <https://docs.soliditylang.org/en/latest/types.html#rational-and-integer-literals>
                    if s.contains('e') {
                        // Parse the exact decimal value first, so mantissas with more digits than
                        // f64 can hold are not rounded. Inputs the parser rejects, such as
                        // negative exponents, fall back to the f64 value below.
                        // Example: 1.2345678901234567891e30 would become 1.2345678901234568e30.
                        if let Ok(value) = DynSolType::Uint(256)
                            .coerce_str(&s)
                            .or_else(|_| DynSolType::Int(256).coerce_str(&s))
                        {
                            return Ok(value);
                        }

                        // Calling Number::to_string with powers of ten formats the number using
                        // scientific notation and causes from_dec_str to fail. Using format! with
                        // f64 keeps the full number representation.
                        // Example: 100000000000000000000 becomes 1e20 when Number::to_string is
                        // used.
                        let fallback_s = f.to_string();
                        if let Ok(n) = fallback_s.parse() {
                            return Ok(DynSolValue::Uint(n, 256));
                        }
                        if let Ok(n) = I256::from_dec_str(&fallback_s) {
                            return Ok(DynSolValue::Int(n, 256));
                        }
                    }

                    if let Ok(n) = s.parse() {
                        return Ok(DynSolValue::Uint(n, 256));
                    }
                    if let Ok(n) = s.parse() {
                        return Ok(DynSolValue::Int(n, 256));
                    }
                }
            }

            Err(fmt_err!("unsupported JSON number: {number}"))
        }
        Value::String(string) => {
            //  Hanfl hex strings
            if let Some(mut val) = string.strip_prefix("0x") {
                let s;
                if val.len() == 39 {
                    return Err(format!("Cannot parse \"{val}\" as an address. If you want to specify address, prepend zero to the value.").into());
                }
                if !val.len().is_multiple_of(2) {
                    s = format!("0{val}");
                    val = &s[..];
                }
                if let Ok(bytes) = hex::decode(val) {
                    return Ok(match bytes.len() {
                        20 => DynSolValue::Address(Address::from_slice(&bytes)),
                        32 => DynSolValue::FixedBytes(B256::from_slice(&bytes), 32),
                        _ => DynSolValue::Bytes(bytes),
                    });
                }
            }

            // Handle large numbers that were potentially encoded as strings because they exceed the
            // capacity of a 64-bit integer.
            // Note that number-like strings that *could* fit in an `i64`/`u64` will fall through
            // and be treated as literal strings.
            if let Ok(n) = string.parse::<I256>()
                && i64::try_from(n).is_err()
            {
                return Ok(DynSolValue::Int(n, 256));
            } else if let Ok(n) = string.parse::<U256>()
                && u64::try_from(n).is_err()
            {
                return Ok(DynSolValue::Uint(n, 256));
            }

            // Otherwise, treat as a regular string
            Ok(DynSolValue::String(string.to_owned()))
        }
    }
}

fn parse_fixed_array(
    value: &Value,
    type_description: &str,
    defs: &StructDefinitions,
) -> Option<Result<DynSolValue>> {
    let root_end = type_description.find('[')?;
    let root = &type_description[..root_end];
    let (ty, custom) = match defs.get(root) {
        Ok(Some(_)) => {
            (DynSolType::parse(&format!("bool{}", &type_description[root_end..])).ok()?, true)
        }
        Ok(None) if root.contains('.') => return None,
        Ok(None) => (DynSolType::parse(type_description).ok()?, false),
        Err(_) => return None,
    };
    if !contains_fixed_array(&ty) {
        return None;
    }

    Some(if custom { parse_json_custom_array(value, &ty, defs) } else { parse_json_as(value, &ty) })
}

fn parse_json_custom_array(
    value: &Value,
    ty: &DynSolType,
    defs: &StructDefinitions,
) -> Result<DynSolValue> {
    match (value, ty) {
        (Value::Array(values), DynSolType::Array(inner)) => values
            .iter()
            .map(|value| parse_json_custom_array(value, inner, defs))
            .collect::<Result<_>>()
            .map(DynSolValue::Array),
        (Value::Array(values), DynSolType::FixedArray(inner, len)) => {
            ensure!(values.len() == *len, "array length mismatch");
            values
                .iter()
                .map(|value| parse_json_custom_array(value, inner, defs))
                .collect::<Result<_>>()
                .map(DynSolValue::FixedArray)
        }
        (_, DynSolType::Bool) => _json_value_to_token(value, defs),
        _ => bail!("expected array"),
    }
}

fn contains_fixed_array(ty: &DynSolType) -> bool {
    match ty {
        DynSolType::FixedArray(_, _) => true,
        DynSolType::Array(inner) => contains_fixed_array(inner),
        _ => false,
    }
}

/// Serializes a key:value pair to a specific object. If the key is valueKey, the value is
/// expected to be an object, which will be set as the root object for the provided object key,
/// overriding the whole root object if the object key already exists. By calling this function
/// multiple times, the user can serialize multiple KV pairs to the same object. The value can be of
/// any type, even a new object in itself. The function will return a stringified version of the
/// object, so that the user can use that as a value to a new invocation of the same function with a
/// new object key. This enables the user to reuse the same function to crate arbitrarily complex
/// object structures (JSON).
fn serialize_json(
    state: &mut CheatcodesCore,
    object_key: &str,
    value_key: &str,
    value: DynSolValue,
) -> Result {
    let value = foundry_common::fmt::serialize_value_as_json(value, state.struct_defs(), false)?;
    let map = state.serialized_jsons.entry(object_key.into()).or_default();
    map.insert(value_key.into(), value);
    let stringified = serde_json::to_string(map).unwrap();
    Ok(stringified.abi_encode())
}

/// Resolves a [DynSolType] from user input.
pub(super) fn resolve_type(
    type_description: &str,
    struct_defs: Option<&StructDefinitions>,
) -> Result<DynSolType> {
    let ordered_ty = |ty| -> Result<DynSolType> {
        if let Some(defs) = struct_defs { reorder_type(ty, defs) } else { Ok(ty) }
    };

    if let Ok(ty) = DynSolType::parse(type_description) {
        return ordered_ty(ty);
    };

    if let Ok(encoded) = EncodeType::parse(type_description)
        && let Some(main) = encoded.types.first()
    {
        let main_type = main.type_name;
        let mut resolver = Resolver::default();
        for t in &encoded.types {
            resolver.ingest(t.to_owned());
        }

        // Get the alphabetically-sorted type from the resolver, and reorder if necessary.
        return ordered_ty(resolver.resolve(main_type)?);
    }

    bail!("type description should be a valid Solidity type or a EIP712 `encodeType` string")
}

/// Upserts a value into a JSON object based on an object-key path.
///
/// This function navigates through a mutable `serde_json::Value` object using a
/// path-like key. It creates nested JSON objects if they do not exist along the path.
/// The value is inserted at the final key in the path.
///
/// # Arguments
///
/// * `data` - A mutable reference to the `serde_json::Value` to be modified.
/// * `value` - The string representation of the value to upsert. This string is first parsed as
///   JSON, and if that fails, it's treated as a plain JSON string.
/// * `key` - A path of dot-separated or bracket-quoted object keys.
pub(super) fn upsert_json_value(data: &mut Value, value: &str, key: &str) -> Result<()> {
    let parts = split_json_value_key(key)?;

    // Separate the final key from the path.
    // Traverse the objects, creating intermediary ones if necessary.
    if let Some((key_to_insert, path_to_parent)) = parts.split_last() {
        let mut current_level = data;

        for segment in path_to_parent {
            let Some(obj) = current_level.as_object_mut() else {
                bail!("path segment '{segment}' does not resolve to an object.");
            };
            current_level = obj.entry(segment.clone()).or_insert(Value::Object(Map::new()));
        }

        // Upsert the new value
        let Some(parent_obj) = current_level.as_object_mut() else {
            bail!("final destination is not an object, cannot insert key.");
        };
        parent_obj.insert(key_to_insert.clone(), parse_json_or_string(value));
    }

    Ok(())
}

/// Parses only literal object keys; JSONPath selectors cannot create missing keys unambiguously.
fn split_json_value_key(key: &str) -> Result<Vec<String>> {
    let invalid = || {
        fmt_err!(
            "invalid JSON write path '{key}': expected dot-separated keys or quoted bracket keys"
        )
    };
    let mut path =
        if key == "$" || key.starts_with("$.") || key.starts_with("$[") { &key[1..] } else { key };
    let mut parts = Vec::new();

    while !path.is_empty() {
        if let Some(rest) = path.strip_prefix('.') {
            path = rest;
            if path.is_empty() || path.starts_with('.') {
                return Err(invalid());
            }
        } else if !parts.is_empty() && !path.starts_with('[') {
            return Err(invalid());
        }

        if let Some(quoted) = path.strip_prefix('[') {
            let Some(quote @ ('\'' | '"')) = quoted.chars().next() else {
                return Err(invalid());
            };
            let quoted = &quoted[quote.len_utf8()..];
            let mut chars = quoted.char_indices().peekable();
            let mut segment = String::new();
            let mut end = None;
            while let Some((index, ch)) = chars.next() {
                if ch == '\\' && chars.peek().is_some_and(|(_, next)| *next == quote) {
                    chars.next();
                    segment.push(quote);
                } else if ch == quote {
                    end = Some(index + ch.len_utf8());
                    break;
                } else {
                    segment.push(ch);
                }
            }
            let Some(end) = end else { return Err(invalid()) };
            path = quoted[end..].strip_prefix(']').ok_or_else(invalid)?;
            parts.push(segment);
        } else {
            let end = path.find(['.', '[']).unwrap_or(path.len());
            let segment = &path[..end];
            if segment.is_empty() || segment.chars().any(|ch| matches!(ch, ']' | '*' | '?')) {
                return Err(invalid());
            }
            parts.push(segment.to_owned());
            path = &path[end..];
        }
    }

    ensure!(!parts.is_empty(), "'valueKey' cannot be empty or just '$'");
    Ok(parts)
}

/// Splits the `valueKey` of a write cheatcode into the object keys leading to the value.
pub(super) fn split_value_key(key: &str) -> Result<Vec<String>> {
    // Parse the path key into segments.
    let canonical_key = canonicalize_json_path(key);
    let parts = canonical_key
        .strip_prefix("$.")
        .unwrap_or(key)
        .split('.')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();

    ensure!(!parts.is_empty(), "'valueKey' cannot be empty or just '$'");

    Ok(parts)
}

/// Recursively traverses a `DynSolType` and reorders the fields of any
/// `CustomStruct` variants according to the provided `StructDefinitions`.
///
/// This is necessary because the EIP-712 resolver sorts struct fields alphabetically,
/// but we want to respect the order defined in the Solidity source code.
fn reorder_type(ty: DynSolType, struct_defs: &StructDefinitions) -> Result<DynSolType> {
    match ty {
        DynSolType::CustomStruct { name, prop_names, tuple } => {
            if let Some(def) = struct_defs.get(&name)? {
                // The incoming `prop_names` and `tuple` are alphabetically sorted.
                let type_map: std::collections::HashMap<String, DynSolType> =
                    prop_names.into_iter().zip(tuple).collect();

                let mut sorted_props = Vec::with_capacity(def.len());
                let mut sorted_tuple = Vec::with_capacity(def.len());
                for (field_name, _) in def {
                    sorted_props.push(field_name.clone());
                    if let Some(field_ty) = type_map.get(field_name) {
                        sorted_tuple.push(reorder_type(field_ty.clone(), struct_defs)?);
                    } else {
                        bail!(
                            "mismatch between struct definition and type description: field '{field_name}' not found in provided type for struct '{name}'"
                        );
                    }
                }
                Ok(DynSolType::CustomStruct { name, prop_names: sorted_props, tuple: sorted_tuple })
            } else {
                // No definition found, so we can't reorder. However, we still reorder its children
                // in case they have known structs.
                let new_tuple = tuple
                    .into_iter()
                    .map(|t| reorder_type(t, struct_defs))
                    .collect::<Result<Vec<_>>>()?;
                Ok(DynSolType::CustomStruct { name, prop_names, tuple: new_tuple })
            }
        }
        DynSolType::Array(inner) => {
            Ok(DynSolType::Array(Box::new(reorder_type(*inner, struct_defs)?)))
        }
        DynSolType::FixedArray(inner, len) => {
            Ok(DynSolType::FixedArray(Box::new(reorder_type(*inner, struct_defs)?), len))
        }
        DynSolType::Tuple(inner) => Ok(DynSolType::Tuple(
            inner.into_iter().map(|t| reorder_type(t, struct_defs)).collect::<Result<Vec<_>>>()?,
        )),
        _ => Ok(ty),
    }
}

/// Parses `s` as JSON, or as a JSON string if it is not valid JSON.
pub(super) fn parse_json_or_string(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::FixedBytes;
    use foundry_common::fmt::{TypeDefMap, serialize_value_as_json};
    use proptest::{arbitrary::any, prop_oneof, strategy::Strategy};
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn test_write_json_quoted_object_keys() {
        let mut data = json!({"a.b": 1, "x": {"0xAb.c": 2}, "can't": 0, "a\"b": 0});
        for (path, number) in [
            (r#".["a.b"]"#, 3),
            ("$['a.b']", 4),
            (r#".x["0xAb.c"]"#, 5),
            (".x.['0xAb.c']", 6),
            (".new['child.key'].value", 7),
            (".parent.child.value", 8),
            (r#".["a\"b]"]"#, 9),
            (r#".['a\'b]']"#, 10),
            (".can't", 11),
            (r#".a"b"#, 12),
            (".new.can't.value", 13),
        ] {
            upsert_json_value(&mut data, &number.to_string(), path).unwrap();
            assert_eq!(select(&data, path).unwrap(), vec![&json!(number)], "{path}");
        }

        assert_eq!(
            data,
            json!({
                "a.b": 4,
                "x": {"0xAb.c": 6},
                "new": {"child.key": {"value": 7}, "can't": {"value": 13}},
                "parent": {"child": {"value": 8}},
                "a\"b]": 9,
                "a'b]": 10,
                "can't": 11,
                "a\"b": 12,
            })
        );
    }

    #[test]
    fn test_write_json_rejects_unsupported_paths_without_mutation() {
        for path in [
            "",
            "$",
            ".",
            ".x[0]",
            ".x[*]",
            ".x[?(@.a)]",
            ".x.*",
            ".x..y",
            ".x['unterminated]",
            ".x['a.b']tail",
            ".x[foo]",
            ".x.",
        ] {
            let mut data = json!({"x": {"a": 1}});
            let original = data.clone();
            assert!(upsert_json_value(&mut data, "2", path).is_err(), "{path}");
            assert_eq!(data, original, "{path}");
        }
    }

    #[test]
    fn test_json_scientific_notation_keeps_precision() {
        let value: Value = serde_json::from_str(
            "[1.2345678901234567891e30, -1.2345678901234567891e30, 1e20, 1.5e1, 1200e-2]",
        )
        .unwrap();
        let expected = DynSolValue::Array(vec![
            DynSolValue::Uint(U256::from(1234567890123456789100000000000u128), 256),
            DynSolValue::Int(I256::try_from(-1234567890123456789100000000000i128).unwrap(), 256),
            DynSolValue::Uint(U256::from(10u128.pow(20)), 256),
            DynSolValue::Uint(U256::from(15), 256),
            DynSolValue::Uint(U256::from(12), 256),
        ]);
        assert_eq!(json_value_to_token(&value, None).unwrap(), expected);
    }

    #[test]
    fn test_parse_json_comments() {
        let value = parse_json_str(
            r#"{
                // A line comment.
                "value": 42,
                /* A block comment. */
                "url": "https://example.com/path/*literal*/"
            }"#,
        )
        .unwrap();

        assert_eq!(value["value"], 42);
        assert_eq!(value["url"], "https://example.com/path/*literal*/");

        let error = parse_json_str(r#"{"value": 42} /* unterminated"#).unwrap_err();
        assert!(error.to_string().contains("unterminated block comment"));
    }

    #[test]
    fn parsed_documents_are_reused() {
        let parsed = ParsedDocuments::new();
        let reparsed = |source: &str| {
            let mut reparsed = false;
            let document = parsed.get_or_parse(source, |source| {
                reparsed = true;
                Ok(source.len())
            });
            assert_eq!(*document.unwrap(), source.len());
            reparsed
        };

        // The least recently used document makes room for a new one.
        for source in ["", "1", "22", "333"] {
            assert!(reparsed(source));
        }
        assert!(!reparsed(""));
        assert!(reparsed("4444"));
        assert!(!reparsed(""));
        assert!(reparsed("1"));

        // Errors and very long documents are not kept.
        assert!(parsed.get_or_parse("bad", |_| bail!("bad")).is_err());
        assert!(reparsed("bad"));
        let long = "x".repeat(ParsedDocuments::<usize>::MAX_LEN + 1);
        assert!(reparsed(&long) && reparsed(&long));
        assert!(!reparsed("bad"));

        // A long document only leaves room for the latest ones that fit next to it.
        assert!(reparsed(&long[4..]));
        assert!(!reparsed("bad") && !reparsed(&long[4..]));
        assert!(reparsed(""));
        assert!(reparsed("4444"));
        assert!(!reparsed("") && reparsed(&long[4..]));
    }

    /// Returns `true` if `serialize_value_as_json` writes `s` as a JSON object, which does not
    /// roundtrip.
    fn is_json_object(s: &str) -> bool {
        serialize_value_as_json(DynSolValue::String(s.to_string()), None, false)
            .is_ok_and(|json| json.is_object())
    }

    /// Returns `true` if `value` holds a string that `is_json_object` matches.
    fn has_json_object_string(value: &DynSolValue) -> bool {
        match value {
            DynSolValue::String(s) => is_json_object(s),
            DynSolValue::Array(v) | DynSolValue::FixedArray(v) | DynSolValue::Tuple(v) => {
                v.iter().any(has_json_object_string)
            }
            DynSolValue::CustomStruct { tuple, .. } => tuple.iter().any(has_json_object_string),
            _ => false,
        }
    }

    fn valid_value(value: &DynSolValue) -> bool {
        (match value {
            DynSolValue::String(s) if is_json_object(s) => false,

            DynSolValue::Tuple(_) | DynSolValue::CustomStruct { .. } => false,

            DynSolValue::Array(v) | DynSolValue::FixedArray(v) => v.iter().all(valid_value),
            _ => true,
        }) && value.as_type().is_some()
    }

    /// [DynSolValue::Bytes] of length 32 and 20 are converted to [DynSolValue::FixedBytes] and
    /// [DynSolValue::Address] respectively. Thus, we can't distinguish between address and bytes of
    /// length 20 during decoding. Because of that, there are issues with handling of arrays of
    /// those types.
    fn fixup_guessable(value: DynSolValue) -> DynSolValue {
        match value {
            DynSolValue::Array(mut v) | DynSolValue::FixedArray(mut v) => {
                if let Some(DynSolValue::Bytes(_)) = v.first() {
                    v.retain(|v| {
                        let len = v.as_bytes().unwrap().len();
                        len != 32 && len != 20
                    })
                }
                DynSolValue::Array(v.into_iter().map(fixup_guessable).collect())
            }
            DynSolValue::FixedBytes(v, _) => DynSolValue::FixedBytes(v, 32),
            DynSolValue::Bytes(v) if v.len() == 32 => {
                DynSolValue::FixedBytes(FixedBytes::from_slice(&v), 32)
            }
            DynSolValue::Bytes(v) if v.len() == 20 => DynSolValue::Address(Address::from_slice(&v)),
            _ => value,
        }
    }

    fn guessable_types() -> impl proptest::strategy::Strategy<Value = DynSolValue> {
        any::<DynSolValue>().prop_map(fixup_guessable).prop_filter("invalid value", valid_value)
    }

    /// A proptest strategy for generating a (simple) `DynSolValue::CustomStruct`
    /// and its corresponding `StructDefinitions` object.
    fn custom_struct_strategy() -> impl Strategy<Value = (StructDefinitions, DynSolValue)> {
        // Define a strategy for basic field names and values.
        let field_name_strat = "[a-z]{4,12}";
        let field_value_strat = prop_oneof![
            any::<bool>().prop_map(DynSolValue::Bool),
            any::<u32>().prop_map(|v| DynSolValue::Uint(U256::from(v), 256)),
            any::<[u8; 20]>().prop_map(Address::from).prop_map(DynSolValue::Address),
            any::<[u8; 32]>().prop_map(B256::from).prop_map(|b| DynSolValue::FixedBytes(b, 32)),
            ".*".prop_filter("invalid string value", |s| !is_json_object(s))
                .prop_map(DynSolValue::String),
        ];

        // Combine them to create a list of unique fields that preserve the random order.
        let fields_strat = proptest::collection::vec((field_name_strat, field_value_strat), 1..8)
            .prop_map(|fields| {
                let mut unique_fields = Vec::with_capacity(fields.len());
                let mut seen_names = HashSet::new();
                for (name, value) in fields {
                    if seen_names.insert(name.clone()) {
                        unique_fields.push((name, value));
                    }
                }
                unique_fields
            });

        // Generate the `CustomStruct` and its definition.
        ("[A-Z][a-z]{4,8}", fields_strat).prop_map(|(struct_name, fields)| {
            let (prop_names, tuple): (Vec<String>, Vec<DynSolValue>) =
                fields.clone().into_iter().unzip();
            let def_fields: Vec<(String, String)> = fields
                .iter()
                .map(|(name, value)| (name.clone(), value.as_type().unwrap().to_string()))
                .collect();
            let mut defs_map = TypeDefMap::default();
            defs_map.insert(struct_name.clone(), def_fields);
            (defs_map.into(), DynSolValue::CustomStruct { name: struct_name, prop_names, tuple })
        })
    }

    // Tests to ensure that conversion [DynSolValue] -> [serde_json::Value] -> [DynSolValue]
    proptest::proptest! {
        #[test]
        fn test_json_roundtrip_guessed(v in guessable_types()) {
            let json = serialize_value_as_json(v.clone(), None, false).unwrap();
            let value = json_value_to_token(&json, None).unwrap();

            // do additional abi_encode -> abi_decode to avoid zero signed integers getting decoded as unsigned and causing assert_eq to fail.
            let decoded = v.as_type().unwrap().abi_decode(&value.abi_encode()).unwrap();
            assert_eq!(decoded, v);
        }

        #[test]
        fn test_json_roundtrip(v in any::<DynSolValue>().prop_filter("filter out values without type", |v| v.as_type().is_some() && !has_json_object_string(v))) {
            let json = serialize_value_as_json(v.clone(), None, false).unwrap();
            let value = parse_json_as(&json, &v.as_type().unwrap()).unwrap();
            assert_eq!(value, v);
        }

        #[test]
        fn test_json_roundtrip_with_struct_defs((struct_defs, v) in custom_struct_strategy()) {
            let json = serialize_value_as_json(v.clone(), Some(&struct_defs), false).unwrap();
            let sol_type = v.as_type().unwrap();
            let parsed_value = parse_json_as(&json, &sol_type).unwrap();
            assert_eq!(parsed_value, v);
        }
    }

    #[test]
    fn test_resolve_type_with_definitions() -> Result<()> {
        // Define a struct with fields in a specific order (not alphabetical)
        let mut struct_defs = TypeDefMap::new();
        struct_defs.insert(
            "Apple".to_string(),
            vec![
                ("color".to_string(), "string".to_string()),
                ("sweetness".to_string(), "uint8".to_string()),
                ("sourness".to_string(), "uint8".to_string()),
            ],
        );
        struct_defs.insert(
            "FruitStall".to_string(),
            vec![
                ("name".to_string(), "string".to_string()),
                ("apples".to_string(), "Apple[]".to_string()),
            ],
        );

        // Simulate resolver output: type string, using alphabetical order for fields.
        let ty_desc = "FruitStall(Apple[] apples,string name)Apple(string color,uint8 sourness,uint8 sweetness)";

        // Resolve type and ensure struct definition order is preserved.
        let ty = resolve_type(ty_desc, Some(&struct_defs.into())).unwrap();
        if let DynSolType::CustomStruct { name, prop_names, tuple } = ty {
            assert_eq!(name, "FruitStall");
            assert_eq!(prop_names, vec!["name", "apples"]);
            assert_eq!(tuple.len(), 2);
            assert_eq!(tuple[0], DynSolType::String);

            if let DynSolType::Array(apple_ty_boxed) = &tuple[1]
                && let DynSolType::CustomStruct { name, prop_names, tuple } = &**apple_ty_boxed
            {
                assert_eq!(*name, "Apple");
                // Check that the inner struct's fields are also in definition order.
                assert_eq!(*prop_names, vec!["color", "sweetness", "sourness"]);
                assert_eq!(
                    *tuple,
                    vec![DynSolType::String, DynSolType::Uint(8), DynSolType::Uint(8)]
                );

                return Ok(());
            }
        }
        panic!("Expected FruitStall and Apple to be CustomStruct");
    }

    #[test]
    fn test_resolve_type_without_definitions() -> Result<()> {
        // Simulate resolver output: type string, using alphabetical order for fields.
        let ty_desc = "Person(bool active,uint256 age,string name)";

        // Resolve the type without providing any struct definitions and ensure that original
        // (alphabetical) order is unchanged.
        let ty = resolve_type(ty_desc, None).unwrap();
        if let DynSolType::CustomStruct { name, prop_names, tuple } = ty {
            assert_eq!(name, "Person");
            assert_eq!(prop_names, vec!["active", "age", "name"]);
            assert_eq!(tuple.len(), 3);
            assert_eq!(tuple, vec![DynSolType::Bool, DynSolType::Uint(256), DynSolType::String]);
            return Ok(());
        }
        panic!("Expected Person to be CustomStruct");
    }

    #[test]
    fn test_resolve_type_bare_struct_name_errors_instead_of_panicking() {
        // `EncodeType::parse` succeeds with an empty type list for inputs without `(`.
        let err = resolve_type("Foo", None).unwrap_err();
        assert!(
            err.to_string().contains("valid Solidity type or a EIP712 `encodeType` string"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_parse_fixed_array() {
        let mut struct_defs = TypeDefMap::new();
        struct_defs.insert(
            "Contract.Child".to_string(),
            vec![("value".to_string(), "uint256".to_string())],
        );
        let struct_defs = StructDefinitions::from(struct_defs);

        let value = serde_json::json!([[1], [2]]);
        assert!(parse_fixed_array(&value, "uint256[1][]", &struct_defs).unwrap().is_ok());
        assert!(parse_fixed_array(&value, "uint256[", &struct_defs).is_none());
        assert!(parse_fixed_array(&value, "uint256[0]", &struct_defs).is_none());
        assert!(parse_fixed_array(&value, "Contract.Child[", &struct_defs).is_none());
        assert!(parse_fixed_array(&value, "Missing.Child[1]", &struct_defs).is_none());

        let value = serde_json::json!([[{"value": 1}, {"value": 2}]]);
        let parsed =
            parse_fixed_array(&value, "Contract.Child[2][1]", &struct_defs).unwrap().unwrap();
        assert!(matches!(
            parsed,
            DynSolValue::FixedArray(outer)
                if matches!(&outer[..], [DynSolValue::FixedArray(inner)] if matches!(&inner[..], [DynSolValue::Tuple(_), DynSolValue::Tuple(_)]))
        ));

        let value = serde_json::json!([[{"value": 1}], [{"value": 2}]]);
        assert!(parse_fixed_array(&value, "Contract.Child[1][]", &struct_defs).unwrap().is_ok());
        let value = serde_json::json!([[]]);
        assert!(parse_fixed_array(&value, "Contract.Child[][1]", &struct_defs).unwrap().is_ok());

        let mut ambiguous_defs = TypeDefMap::new();
        ambiguous_defs
            .insert("A.Child".to_string(), vec![("value".to_string(), "uint256".to_string())]);
        ambiguous_defs
            .insert("B.Child".to_string(), vec![("value".to_string(), "uint256".to_string())]);
        let ambiguous_defs = StructDefinitions::from(ambiguous_defs);
        let value = serde_json::json!([{"value": 1}]);
        assert!(parse_fixed_array(&value, "Child[1]", &ambiguous_defs).is_none());
        assert!(parse_fixed_array(&value, "A.Child[1]", &ambiguous_defs).unwrap().is_ok());
    }

    #[test]
    fn test_resolve_type_for_array_of_structs() -> Result<()> {
        // Define a struct with fields in a specific, non-alphabetical order.
        let mut struct_defs = TypeDefMap::new();
        struct_defs.insert(
            "Item".to_string(),
            vec![
                ("name".to_string(), "string".to_string()),
                ("price".to_string(), "uint256".to_string()),
                ("id".to_string(), "uint256".to_string()),
            ],
        );

        // Simulate resolver output: type string, using alphabetical order for fields.
        let ty_desc = "Item(uint256 id,string name,uint256 price)";

        // Resolve type and ensure struct definition order is preserved.
        let ty = resolve_type(ty_desc, Some(&struct_defs.into())).unwrap();
        let array_ty = DynSolType::Array(Box::new(ty));
        if let DynSolType::Array(item_ty) = array_ty
            && let DynSolType::CustomStruct { name, prop_names, tuple } = *item_ty
        {
            assert_eq!(name, "Item");
            assert_eq!(prop_names, vec!["name", "price", "id"]);
            assert_eq!(
                tuple,
                vec![DynSolType::String, DynSolType::Uint(256), DynSolType::Uint(256)]
            );
            return Ok(());
        }
        panic!("Expected CustomStruct in array");
    }

    #[test]
    fn test_parse_json_missing_field() {
        // Define a struct with a specific field order.
        let mut struct_defs = TypeDefMap::new();
        struct_defs.insert(
            "Person".to_string(),
            vec![
                ("name".to_string(), "string".to_string()),
                ("age".to_string(), "uint256".to_string()),
            ],
        );

        // JSON missing the "age" field
        let json_str = r#"{ "name": "Alice" }"#;

        // Simulate resolver output: type string, using alphabetical order for fields.
        let type_description = "Person(uint256 age,string name)";
        let ty = resolve_type(type_description, Some(&struct_defs.into())).unwrap();

        // Now, attempt to parse the incomplete JSON using the ordered type.
        let json_value: Value = serde_json::from_str(json_str).unwrap();
        let result = parse_json_as(&json_value, &ty);

        // Should fail with a missing field error because `parse_json_map` requires all fields.
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("field \"age\" not found in JSON object"));
    }

    #[test]
    fn test_serialize_json_with_struct_def_order() {
        // Define a struct with a specific, non-alphabetical field order.
        let mut struct_defs = TypeDefMap::new();
        struct_defs.insert(
            "Item".to_string(),
            vec![
                ("name".to_string(), "string".to_string()),
                ("id".to_string(), "uint256".to_string()),
                ("active".to_string(), "bool".to_string()),
            ],
        );

        // Create a DynSolValue instance for the struct.
        let item_struct = DynSolValue::CustomStruct {
            name: "Item".to_string(),
            prop_names: vec!["name".to_string(), "id".to_string(), "active".to_string()],
            tuple: vec![
                DynSolValue::String("Test Item".to_string()),
                DynSolValue::Uint(U256::from(123), 256),
                DynSolValue::Bool(true),
            ],
        };

        // Serialize the value to JSON and verify that the order is preserved.
        let json_value =
            serialize_value_as_json(item_struct, Some(&struct_defs.into()), false).unwrap();
        let json_string = serde_json::to_string(&json_value).unwrap();
        assert_eq!(json_string, r#"{"name":"Test Item","id":123,"active":true}"#);
    }

    #[test]
    fn test_json_full_cycle_typed_with_struct_defs() {
        // Define a struct with a specific, non-alphabetical field order.
        let mut struct_defs = TypeDefMap::new();
        struct_defs.insert(
            "Wallet".to_string(),
            vec![
                ("owner".to_string(), "address".to_string()),
                ("balance".to_string(), "uint256".to_string()),
                ("id".to_string(), "bytes32".to_string()),
            ],
        );

        // Create the "original" DynSolValue instance.
        let owner_address = Address::repeat_byte(1);
        let wallet_id = B256::repeat_byte(2);
        let original_wallet = DynSolValue::CustomStruct {
            name: "Wallet".to_string(),
            prop_names: vec!["owner".to_string(), "balance".to_string(), "id".to_string()],
            tuple: vec![
                DynSolValue::Address(owner_address),
                DynSolValue::Uint(U256::from(5000), 256),
                DynSolValue::FixedBytes(wallet_id, 32),
            ],
        };

        // Serialize it. The resulting JSON should respect the struct definition order.
        let json_value = serialize_value_as_json(
            original_wallet.clone(),
            Some(&struct_defs.clone().into()),
            false,
        )
        .unwrap();
        let json_string = serde_json::to_string(&json_value).unwrap();
        assert_eq!(
            json_string,
            format!(r#"{{"owner":"{owner_address}","balance":5000,"id":"{wallet_id}"}}"#)
        );

        // Resolve the type, which should also respect the struct definition order.
        let type_description = "Wallet(uint256 balance,bytes32 id,address owner)";
        let resolved_type = resolve_type(type_description, Some(&struct_defs.into())).unwrap();

        // Parse the JSON using the correctly ordered resolved type. Ensure that it is identical to
        // the original one.
        let parsed_value = parse_json_as(&json_value, &resolved_type).unwrap();
        assert_eq!(parsed_value, original_wallet);
    }
}
