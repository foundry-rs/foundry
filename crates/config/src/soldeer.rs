//! Configuration specific to the `forge soldeer` command and the `forge_soldeer` package
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor, value::MapAccessDeserializer},
};
pub use soldeer_core::config::SoldeerConfig;
use std::collections::BTreeMap;

/// Soldeer dependencies config structure when it's defined as a map
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapDependency {
    /// The version of the dependency
    pub version: String,

    /// The url from where the dependency was retrieved
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// The git URL for the source repo
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<String>,

    /// The commit in case git is used as dependency source
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,

    /// The branch in case git is used as dependency source
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,

    /// The git tag in case git is used as dependency source
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,

    /// An optional relative path to the project's root within the repository
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
}

/// Type for Soldeer configs, under dependencies tag in the foundry.toml
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoldeerDependencyConfig(pub BTreeMap<String, SoldeerDependencyValue>);

impl AsRef<Self> for SoldeerDependencyConfig {
    fn as_ref(&self) -> &Self {
        self
    }
}

/// Enum to cover both available formats for defining a dependency
/// `dep = { version = "1.1", url = "https://my-dependency" }`
/// or
/// `dep = "1.1"`
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SoldeerDependencyValue {
    Map(MapDependency),
    Str(String),
}

// Implemented by hand so an invalid entry is reported with the reason, for example a missing
// `version`, instead of serde's "data did not match any variant of untagged enum".
impl<'de> Deserialize<'de> for SoldeerDependencyValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = SoldeerDependencyValue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a version string or a table with a `version` key")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(SoldeerDependencyValue::Str(value.to_string()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                MapDependency::deserialize(MapAccessDeserializer::new(map))
                    .map(SoldeerDependencyValue::Map)
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}
