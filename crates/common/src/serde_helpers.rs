//! Misc Serde helpers for foundry crates.

use alloy_primitives::U64;
use serde::{Deserialize, Deserializer, de};

/// Helper type to parse a `u64` from a JSON number or a hex/decimal string.
#[derive(Copy, Clone, Deserialize)]
#[serde(untagged)]
pub enum Numeric64 {
    /// A JSON number.
    Num(u64),
    /// A hex or decimal string.
    U64(U64),
}

impl From<Numeric64> for u64 {
    fn from(n: Numeric64) -> Self {
        match n {
            Numeric64::Num(n) => n,
            Numeric64::U64(n) => n.to::<Self>(),
        }
    }
}

/// Deserializes an optional integer from a single-element params sequence.
/// Accepts `[]`, `[null]`, `[n]`, `["0x.."]`.
pub fn deserialize_u64_seq_opt<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let seq = Vec::<Option<Numeric64>>::deserialize(deserializer)?;
    if seq.len() > 1 {
        return Err(de::Error::custom(format!(
            "expected params sequence with length 0 or 1 but got {}",
            seq.len()
        )));
    }
    Ok(seq.into_iter().next().flatten().map(Into::into))
}

pub mod duration {
    use serde::{Deserialize, Deserializer};
    use std::time::Duration;

    pub fn serialize<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let d = jiff::SignedDuration::try_from(*duration).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&format!("{d:#}"))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        let d = s.parse::<jiff::SignedDuration>().map_err(serde::de::Error::custom)?;
        d.try_into().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::IntoDeserializer;
    use serde_json::json;

    fn parse_optional_u64_param(
        value: serde_json::Value,
    ) -> Result<Option<u64>, serde_json::Error> {
        deserialize_u64_seq_opt(value.into_deserializer())
    }

    #[test]
    fn deserialize_u64_seq_opt_accepts_empty_null_and_single_param_sequence() {
        for value in [json!([]), json!([null])] {
            assert_eq!(parse_optional_u64_param(value).unwrap(), None);
        }

        for value in [json!([100]), json!(["0x64"]), json!(["100"])] {
            assert_eq!(parse_optional_u64_param(value).unwrap(), Some(100));
        }

        assert_eq!(parse_optional_u64_param(json!([u64::MAX])).unwrap(), Some(u64::MAX));
    }

    #[test]
    fn deserialize_u64_seq_opt_rejects_invalid_shape_and_overflow() {
        for value in [
            json!([1, 2]),
            json!(100),
            json!("0x64"),
            json!([["0x64"]]),
            json!(["0x10000000000000000"]),
            json!(["18446744073709551616"]),
        ] {
            assert!(parse_optional_u64_param(value).is_err());
        }
    }
}
