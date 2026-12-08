//! Represents an entire build

use crate::compilers::{
    CompilationError, CompilerContract, CompilerInput, CompilerOutput, Language,
};
use foundry_compilers_artifacts::SourceCoverage;
use foundry_compilers_core::{error::Result, utils};
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

pub const ETHERS_FORMAT_VERSION: &str = "ethers-rs-sol-build-info-1";

// A hardhat compatible build info representation
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildInfo<I, O> {
    pub id: String,
    #[serde(rename = "_format")]
    pub format: String,
    pub solc_version: Version,
    pub solc_long_version: Version,
    pub input: I,
    pub output: O,
}

impl<I: DeserializeOwned, O: DeserializeOwned> BuildInfo<I, O> {
    /// Deserializes the `BuildInfo` object from the given file
    pub fn read(path: &Path) -> Result<Self> {
        utils::read_json_file(path)
    }
}

/// Collects the instrumented coverage maps of a compiler output, by source id.
fn source_coverage<E, C>(output: &CompilerOutput<E, C>) -> BTreeMap<u32, SourceCoverage> {
    output
        .sources
        .values()
        .filter_map(|source| Some((source.id, source.coverage.clone()?)))
        .collect()
}

/// Additional context we cache for each compiler run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildContext<L> {
    /// Mapping from internal compiler source id to path of the source file.
    pub source_id_to_path: BTreeMap<u32, PathBuf>,
    /// Language of the compiler.
    pub language: L,
    /// Preprocessor edits by source id, sorted by start offset.
    ///
    /// Compiler source locations refer to the edited sources.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_edits: BTreeMap<u32, Vec<SourceEdit>>,
    /// Instrumented coverage map by source id, present only for coverage builds.
    ///
    /// The map is per-source compiler output, not an artifact, so caching it here lets a warm
    /// build serve it from the reloaded build info instead of recompiling.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub coverage: BTreeMap<u32, SourceCoverage>,
}

impl<L: Language> BuildContext<L> {
    pub fn new<I, E, C>(input: &I, output: &CompilerOutput<E, C>) -> Result<Self>
    where
        I: CompilerInput<Language = L>,
    {
        let mut source_id_to_path = BTreeMap::new();

        let input_sources = input.sources().map(|(path, _)| path).collect::<HashSet<_>>();
        for (path, source) in &output.sources {
            if input_sources.contains(path.as_path()) {
                source_id_to_path.insert(source.id, path.clone());
            }
        }

        Ok(Self {
            source_id_to_path,
            language: input.language(),
            source_edits: BTreeMap::new(),
            coverage: source_coverage(output),
        })
    }

    pub fn join_all(&mut self, root: &Path) {
        self.source_id_to_path.values_mut().for_each(|path| {
            *path = root.join(path.as_path());
        });
    }

    pub fn with_joined_paths(mut self, root: &Path) -> Self {
        self.join_all(root);
        self
    }
}

/// A replacement a preprocessor applied to a source before compilation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceEdit {
    /// Start of the replaced byte range in the original source.
    pub start: usize,
    /// End of the replaced byte range in the original source.
    pub end: usize,
    /// Byte length of the replacement.
    pub len: usize,
}

impl SourceEdit {
    /// Maps a byte offset in the edited source back to the original source.
    ///
    /// `edits` must be sorted by start offset. Offsets inside a replacement map to its start.
    pub fn original_offset(edits: &[Self], offset: usize) -> usize {
        let mut shift = 0isize;
        for edit in edits {
            let start = edit.start.saturating_add_signed(shift);
            if offset < start {
                break;
            }
            if offset < start + edit.len {
                return edit.start;
            }
            shift += edit.len as isize - (edit.end - edit.start) as isize;
        }
        offset.saturating_add_signed(-shift)
    }
}

/// Represents `BuildInfo` object
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawBuildInfo<L> {
    /// The hash that identifies the BuildInfo
    pub id: String,
    #[serde(flatten)]
    pub build_context: BuildContext<L>,
    /// serialized `BuildInfo` json
    #[serde(flatten)]
    pub build_info: BTreeMap<String, serde_json::Value>,
}

// === impl RawBuildInfo ===

impl<L: Language> RawBuildInfo<L> {
    /// Serializes a `BuildInfo` object
    pub fn new<I: CompilerInput<Language = L>, E: CompilationError, C: CompilerContract>(
        input: &I,
        output: &CompilerOutput<E, C>,
        full_build_info: bool,
    ) -> Result<Self> {
        let version = input.version().clone();
        let build_context = if let Some(payload) = &output.build_info {
            BuildContext {
                source_id_to_path: payload.source_id_to_path.clone(),
                language: input.language(),
                source_edits: BTreeMap::new(),
                coverage: source_coverage(output),
            }
        } else {
            BuildContext::new(input, output)?
        };

        let solc_short = format!("{}.{}.{}", version.major, version.minor, version.patch);
        let input = if let Some(payload) = &output.build_info {
            payload.input.clone()
        } else {
            serde_json::to_value(input)?
        };
        let id = utils::unique_hash_many([
            ETHERS_FORMAT_VERSION,
            &version.to_string(),
            &serde_json::to_string(&input)?,
        ]);

        let mut build_info = BTreeMap::new();

        if full_build_info {
            build_info.insert("_format".to_string(), serde_json::to_value(ETHERS_FORMAT_VERSION)?);
            build_info.insert("solcVersion".to_string(), serde_json::to_value(&solc_short)?);
            build_info.insert("solcLongVersion".to_string(), serde_json::to_value(&version)?);
            build_info.insert("input".to_string(), input);
            let output = if let Some(payload) = &output.build_info {
                let mut payload_output = payload.output.clone();
                if !output.metadata.is_empty() {
                    payload_output["metadata"] = serde_json::to_value(&output.metadata)?;
                }
                payload_output
            } else {
                serde_json::to_value(output)?
            };
            build_info.insert("output".to_string(), output);
        }

        Ok(Self { id, build_info, build_context })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compilers::solc::SolcVersionedInput;
    use foundry_compilers_artifacts::{Contract, Error, SolcLanguage, Sources, sources::Source};

    #[test]
    fn maps_edited_offsets_to_original() {
        // "abcdef" -> "aXXXcef": "b" grows to three bytes and "d" is removed.
        let edits =
            [SourceEdit { start: 1, end: 2, len: 3 }, SourceEdit { start: 3, end: 4, len: 0 }];
        let original = [0, 1, 1, 1, 2, 4, 5];
        for (offset, expected) in original.into_iter().enumerate() {
            assert_eq!(SourceEdit::original_offset(&edits, offset), expected, "offset {offset}");
        }
        assert_eq!(SourceEdit::original_offset(&[], 7), 7);
    }

    #[test]
    fn build_info_serde() {
        let v: Version = "0.8.4+commit.c7e474f2".parse().unwrap();
        let input = SolcVersionedInput::build(
            Sources::from([(PathBuf::from("input.sol"), Source::new(""))]),
            Default::default(),
            SolcLanguage::Solidity,
            v,
        );
        let output = CompilerOutput::<Error, Contract>::default();
        let raw_info = RawBuildInfo::new(&input, &output, true).unwrap();
        let _info: BuildInfo<SolcVersionedInput, CompilerOutput<Error, Contract>> =
            serde_json::from_str(&serde_json::to_string(&raw_info).unwrap()).unwrap();
    }
}
