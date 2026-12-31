use serde::{Deserialize, Serialize};
use std::{fmt, fmt::Write, str::FromStr};

/// Represents the source location of a node: `<start byte>:<length>:<source index>`.
///
/// The `start`, `length` and `index` can be -1 which is represented as `None`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceLocation {
    pub start: Option<usize>,
    pub length: Option<usize>,
    pub index: Option<usize>,
}

impl FromStr for SourceLocation {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (start, length, index) = parse_location::<isize>(s)?;
        Ok(Self { start: usize::try_from(start).ok(), length, index })
    }
}

// Only the full AST accepts a signed start offset.
pub(super) fn parse_location<T: FromStr>(
    s: &str,
) -> Result<(T, Option<usize>, Option<usize>), String> {
    let invalid = || format!("{s} invalid source location");
    let mut fields = s.split(':');
    let start = fields.next().and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    let mut next = || {
        let value = fields.next().and_then(|v| v.parse::<isize>().ok()).ok_or_else(invalid)?;
        Ok::<_, String>(usize::try_from(value).ok())
    };
    Ok((start, next()?, next()?))
}

impl fmt::Display for SourceLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, field) in [self.start, self.length, self.index].into_iter().enumerate() {
            if i != 0 {
                f.write_char(':')?;
            }
            match field {
                Some(value) => value.fmt(f)?,
                None => f.write_str("-1")?,
            }
        }
        Ok(())
    }
}

/// Function mutability specifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StateMutability {
    Payable,
    Pure,
    Nonpayable,
    View,
}

/// Variable mutability specifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mutability {
    Mutable,
    Immutable,
    Constant,
}

/// Storage location specifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageLocation {
    Calldata,
    Default,
    Memory,
    Storage,
    Transient,
}

/// Visibility specifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    External,
    Public,
    Internal,
    Private,
}

/// A type description.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeDescriptions {
    pub type_identifier: Option<String>,
    pub type_string: Option<String>,
}
