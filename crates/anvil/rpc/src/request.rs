use serde::{
    Deserialize, Deserializer, Serialize,
    de::{MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::value::RawValue;
use std::fmt;

/// A JSON-RPC request object, a method call
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcMethodCall {
    /// The version of the protocol
    pub jsonrpc: Version,
    /// The name of the method to execute
    pub method: String,
    /// An array or object containing the parameters to be passed to the function.
    #[serde(default = "no_params")]
    pub params: RequestParams,
    /// The identifier for this request issued by the client,
    /// An [Id] must be a String, null or a number.
    /// If missing it's considered a notification in [Version::V2]
    pub id: Id,
}

impl RpcMethodCall {
    pub fn id(&self) -> Id {
        self.id.clone()
    }
}

/// Represents a JSON-RPC request which is considered a notification (missing [Id] optional
/// [Version])
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcNotification {
    pub jsonrpc: Option<Version>,
    pub method: String,
    #[serde(default = "no_params")]
    pub params: RequestParams,
}

/// Representation of a single JSON-RPC call
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcCall {
    /// the RPC method to invoke
    MethodCall(RpcMethodCall),
    /// A notification (no [Id] provided)
    Notification(RpcNotification),
    /// Invalid call
    Invalid {
        /// id or [Id::Null]
        #[serde(default = "null_id")]
        id: Id,
    },
}

/// Represents a JSON-RPC request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Request {
    /// single json rpc request [RpcCall]
    Single(RpcCall),
    /// batch of several requests
    Batch(Vec<RpcCall>),
}

// An object is a single call and an array is a batch. A batch is decoded entry by entry, so a
// malformed entry becomes [`RpcCall::Invalid`] and the other entries still run.
impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RequestVisitor;

        impl<'de> Visitor<'de> for RequestVisitor {
            type Value = Request;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC request object or a batch of request objects")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RpcCall::deserialize(MapAccessDeserializer::new(map)).map(Request::Single)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut calls = Vec::new();
                // Each entry is buffered as raw JSON first, so a malformed JSON document still
                // fails the request, and an entry decodes from text as a single call does. An error
                // that the raw pass does not check, such as a lone surrogate escape in a string,
                // makes only its entry invalid.
                while let Some(entry) = seq.next_element::<Box<RawValue>>()? {
                    let entry = entry.get();
                    let call = entry.starts_with('{').then(|| serde_json::from_str(entry).ok());
                    calls.push(call.flatten().unwrap_or(RpcCall::Invalid { id: Id::Null }));
                }
                Ok(Request::Batch(calls))
            }
        }

        deserializer.deserialize_any(RequestVisitor)
    }
}

/// Request parameters
// Untagged variants are tried in order, and each failed try builds an error. The variants accept
// disjoint JSON types, so the most common one comes first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum RequestParams {
    /// An array of JSON values
    Array(Vec<serde_json::Value>),
    /// a map of JSON values
    Object(serde_json::Map<String, serde_json::Value>),
    /// no parameters provided
    None,
}

impl From<RequestParams> for serde_json::Value {
    fn from(params: RequestParams) -> Self {
        match params {
            RequestParams::None => Self::Null,
            RequestParams::Array(arr) => arr.into(),
            RequestParams::Object(obj) => obj.into(),
        }
    }
}

const fn no_params() -> RequestParams {
    RequestParams::None
}

/// Represents the version of the RPC protocol
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Version {
    #[serde(rename = "2.0")]
    V2,
}

// Untagged variants are tried in order, and each failed try builds an error. The variants accept
// disjoint JSON types, so the most common one comes first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Number(i64),
    String(String),
    Null,
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(s) => s.fmt(f),
            Self::Number(n) => n.fmt(f),
            Self::Null => f.write_str("null"),
        }
    }
}

const fn null_id() -> Id {
    Id::Null
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_serialize_batch() {
        let batch = Request::Batch(vec![
            RpcCall::MethodCall(RpcMethodCall {
                jsonrpc: Version::V2,
                method: "eth_method".to_owned(),
                params: RequestParams::Array(vec![
                    serde_json::Value::from(999),
                    serde_json::Value::from(1337),
                ]),
                id: Id::Number(1),
            }),
            RpcCall::Notification(RpcNotification {
                jsonrpc: Some(Version::V2),
                method: "eth_method".to_owned(),
                params: RequestParams::Array(vec![serde_json::Value::from(999)]),
            }),
        ]);

        let obj = serde_json::to_string(&batch).unwrap();
        assert_eq!(
            obj,
            r#"[{"jsonrpc":"2.0","method":"eth_method","params":[999,1337],"id":1},{"jsonrpc":"2.0","method":"eth_method","params":[999]}]"#
        );
    }

    #[test]
    fn can_deserialize_batch() {
        let s = r#"[{}, {"jsonrpc": "2.0", "method": "eth_call", "params": [1337,420], "id": 1},{"jsonrpc": "2.0", "method": "notify", "params": [999]}]"#;
        let obj: Request = serde_json::from_str(s).unwrap();
        assert_eq!(
            obj,
            Request::Batch(vec![
                RpcCall::Invalid { id: Id::Null },
                RpcCall::MethodCall(RpcMethodCall {
                    jsonrpc: Version::V2,
                    method: "eth_call".to_owned(),
                    params: RequestParams::Array(vec![
                        serde_json::Value::from(1337),
                        serde_json::Value::from(420)
                    ]),
                    id: Id::Number(1)
                }),
                RpcCall::Notification(RpcNotification {
                    jsonrpc: Some(Version::V2),
                    method: "notify".to_owned(),
                    params: RequestParams::Array(vec![serde_json::Value::from(999)])
                })
            ])
        );

        // A malformed entry is invalid on its own and does not reject the other entries. Its id
        // is null unless the entry is an object with a valid id.
        let s = r#"[{"jsonrpc": "2.0", "method": "eth_call", "id": 1}, 1, [2], {"jsonrpc": "2.0", "method": "eth_call", "id": 1.5}, {"jsonrpc": "2.0", "method": "eth_call", "id": 9223372036854775808}, {"foo": "bar", "id": "x"}]"#;
        let obj: Request = serde_json::from_str(s).unwrap();
        let invalid = RpcCall::Invalid { id: Id::Null };
        assert_eq!(
            obj,
            Request::Batch(vec![
                RpcCall::MethodCall(RpcMethodCall {
                    jsonrpc: Version::V2,
                    method: "eth_call".to_owned(),
                    params: RequestParams::None,
                    id: Id::Number(1)
                }),
                invalid.clone(),
                invalid.clone(),
                invalid.clone(),
                invalid,
                RpcCall::Invalid { id: Id::String("x".to_owned()) },
            ])
        );

        // An entry decodes as a single call does. A JSON integer above `u64::MAX` is a valid
        // param.
        let s = r#"[{"jsonrpc": "2.0", "method": "anvil_setBalance", "params": ["0x00000000000000000000000000000000000000aa", 20000000000000000000], "id": 1}]"#;
        let Request::Batch(calls) = serde_json::from_str(s).unwrap() else { unreachable!() };
        assert_eq!(calls, [serde_json::from_str::<RpcCall>(&s[1..s.len() - 1]).unwrap()]);
        assert!(matches!(calls[0], RpcCall::MethodCall(_)));
        let single: Request = serde_json::from_str(&s[1..s.len() - 1]).unwrap();
        assert_eq!(single, Request::Single(calls[0].clone()));

        // An array is never a single call.
        let obj: Request = serde_json::from_str(r#"["2.0", "eth_call", [], 1]"#).unwrap();
        assert_eq!(obj, Request::Batch(vec![RpcCall::Invalid { id: Id::Null }; 4]));
        assert_eq!(serde_json::from_str::<Request>("[]").unwrap(), Request::Batch(vec![]));

        // A value that is not an object or an array is not a request, and broken JSON inside a
        // batch is still a syntax error.
        assert!(serde_json::from_str::<Request>("1").unwrap_err().is_data());
        assert!(serde_json::from_str::<Request>(r#"["\q,"a"]"#).unwrap_err().is_syntax());
    }

    #[test]
    fn can_serialize_method() {
        let m = RpcMethodCall {
            jsonrpc: Version::V2,
            method: "eth_method".to_owned(),
            params: RequestParams::Array(vec![
                serde_json::Value::from(999),
                serde_json::Value::from(1337),
            ]),
            id: Id::Number(1),
        };

        let obj = serde_json::to_string(&m).unwrap();
        assert_eq!(obj, r#"{"jsonrpc":"2.0","method":"eth_method","params":[999,1337],"id":1}"#);
    }

    #[test]
    fn can_serialize_call_notification() {
        let n = RpcCall::Notification(RpcNotification {
            jsonrpc: Some(Version::V2),
            method: "eth_method".to_owned(),
            params: RequestParams::Array(vec![serde_json::Value::from(999)]),
        });
        let obj = serde_json::to_string(&n).unwrap();
        assert_eq!(obj, r#"{"jsonrpc":"2.0","method":"eth_method","params":[999]}"#);
    }

    #[test]
    fn can_serialize_notification() {
        let n = RpcNotification {
            jsonrpc: Some(Version::V2),
            method: "eth_method".to_owned(),
            params: RequestParams::Array(vec![
                serde_json::Value::from(999),
                serde_json::Value::from(1337),
            ]),
        };
        let obj = serde_json::to_string(&n).unwrap();
        assert_eq!(obj, r#"{"jsonrpc":"2.0","method":"eth_method","params":[999,1337]}"#);
    }

    #[test]
    fn can_deserialize_notification() {
        let s = r#"{"jsonrpc": "2.0", "method": "eth_method", "params": [999,1337]}"#;
        let obj: RpcNotification = serde_json::from_str(s).unwrap();

        assert_eq!(
            obj,
            RpcNotification {
                jsonrpc: Some(Version::V2),
                method: "eth_method".to_owned(),
                params: RequestParams::Array(vec![
                    serde_json::Value::from(999),
                    serde_json::Value::from(1337)
                ])
            }
        );
        let s = r#"{"jsonrpc": "2.0", "method": "foobar"}"#;
        let obj: RpcNotification = serde_json::from_str(s).unwrap();
        assert_eq!(
            obj,
            RpcNotification {
                jsonrpc: Some(Version::V2),
                method: "foobar".to_owned(),
                params: RequestParams::None,
            }
        );
        let s = r#"{"jsonrpc": "2.0", "method": "eth_method", "params": [999,1337], "id": 1}"#;
        let obj: Result<RpcNotification, _> = serde_json::from_str(s);
        assert!(obj.is_err());
    }

    #[test]
    fn can_deserialize_call() {
        let s = r#"{"jsonrpc": "2.0", "method": "eth_method", "params": [999]}"#;
        let obj: RpcCall = serde_json::from_str(s).unwrap();
        assert_eq!(
            obj,
            RpcCall::Notification(RpcNotification {
                jsonrpc: Some(Version::V2),
                method: "eth_method".to_owned(),
                params: RequestParams::Array(vec![serde_json::Value::from(999)])
            })
        );

        let s = r#"{"jsonrpc": "2.0", "method": "eth_method", "params": [999], "id": 1}"#;
        let obj: RpcCall = serde_json::from_str(s).unwrap();
        assert_eq!(
            obj,
            RpcCall::MethodCall(RpcMethodCall {
                jsonrpc: Version::V2,
                method: "eth_method".to_owned(),
                params: RequestParams::Array(vec![serde_json::Value::from(999)]),
                id: Id::Number(1)
            })
        );

        let s = r#"{"jsonrpc": "2.0", "method": "eth_method", "params": [], "id": 1}"#;
        let obj: RpcCall = serde_json::from_str(s).unwrap();
        assert_eq!(
            obj,
            RpcCall::MethodCall(RpcMethodCall {
                jsonrpc: Version::V2,
                method: "eth_method".to_owned(),
                params: RequestParams::Array(vec![]),
                id: Id::Number(1)
            })
        );

        let s = r#"{"jsonrpc": "2.0", "method": "eth_method", "params": null, "id": 1}"#;
        let obj: RpcCall = serde_json::from_str(s).unwrap();
        assert_eq!(
            obj,
            RpcCall::MethodCall(RpcMethodCall {
                jsonrpc: Version::V2,
                method: "eth_method".to_owned(),
                params: RequestParams::None,
                id: Id::Number(1)
            })
        );

        let s = r#"{"jsonrpc": "2.0", "method": "eth_method", "id": 1}"#;
        let obj: RpcCall = serde_json::from_str(s).unwrap();
        assert_eq!(
            obj,
            RpcCall::MethodCall(RpcMethodCall {
                jsonrpc: Version::V2,
                method: "eth_method".to_owned(),
                params: RequestParams::None,
                id: Id::Number(1)
            })
        );
    }
}
