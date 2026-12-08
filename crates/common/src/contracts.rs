//! Commonly used contract types and functions.

use crate::{
    compile::PathOrContractInfo, find_metadata, find_metadata_start, strip_bytecode_placeholders,
};
use alloy_dyn_abi::JsonAbiExt;
use alloy_json_abi::{Event, Function, JsonAbi};
use alloy_primitives::{Address, B256, Bytes, Selector, address, hex};
use eyre::{OptionExt, Result};
use foundry_compilers::{
    ArtifactId, Project, ProjectCompileOutput,
    artifacts::{
        BytecodeObject, CompactBytecode, CompactContractBytecode, CompactContractBytecodeCow,
        CompactDeployedBytecode, ConfigurableContractArtifact, ContractBytecodeSome, Offsets,
        StorageLayout,
    },
    utils::canonicalized,
};
use memchr::memmem;
use std::{
    cmp::Ordering,
    collections::BTreeMap,
    ops::{Deref, Range},
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

/// Libraries' runtime code always starts with the following instruction:
/// `PUSH20 0x0000000000000000000000000000000000000000`
///
/// See: <https://docs.soliditylang.org/en/latest/contracts.html#call-protection-for-libraries>
const CALL_PROTECTION_BYTECODE_PREFIX: [u8; 21] =
    hex!("730000000000000000000000000000000000000000");

/// Immutable holding a library's own address in its runtime code under the IR pipeline, which
/// replaces the `PUSH20` call protection prefix.
const LIBRARY_DEPLOY_ADDRESS_IMMUTABLE: &str = "library_deploy_address";

/// Isolated account used to deploy libraries needed only while executing locally.
///
/// `address(uint160(uint256(keccak256("foundry library deployer"))))`
pub const LIBRARY_DEPLOYER: Address = address!("0x1F95D37F27EA0dEA9C252FC09D5A6eaA97647353");

/// Subset of [CompactBytecode] excluding sourcemaps.
#[expect(missing_docs)]
#[derive(Debug, Clone)]
pub struct BytecodeData {
    pub object: Option<BytecodeObject>,
    pub link_references: BTreeMap<String, BTreeMap<String, Vec<Offsets>>>,
    pub immutable_references: BTreeMap<String, Vec<Offsets>>,
}

impl BytecodeData {
    fn bytes(&self) -> Option<&Bytes> {
        self.object.as_ref().and_then(|b| b.as_bytes())
    }
}

/// Returns whether Solidity deployed code starts with the library call protection prefix.
///
/// See <https://docs.soliditylang.org/en/latest/contracts.html#call-protection-for-libraries>.
fn has_call_protection(code: &BytecodeObject) -> bool {
    match code {
        BytecodeObject::Bytecode(bytes) => bytes.starts_with(&CALL_PROTECTION_BYTECODE_PREFIX),
        BytecodeObject::Unlinked(bytes) => bytes
            .get(..CALL_PROTECTION_BYTECODE_PREFIX.len() * 2)
            .and_then(|prefix| Bytes::from_str(prefix).ok())
            .is_some_and(|prefix| prefix.starts_with(&CALL_PROTECTION_BYTECODE_PREFIX)),
    }
}

/// Returns the length in bytes of `object`, whose unlinked form is hex.
fn object_len(object: &BytecodeObject) -> usize {
    match object {
        BytecodeObject::Bytecode(bytes) => bytes.len(),
        BytecodeObject::Unlinked(hex) => hex.len() / 2,
    }
}

/// Sorts and merges overlapping or adjacent byte ranges.
fn normalize_offsets(offsets: &mut Vec<Offsets>) {
    offsets.sort_by_key(|o| o.start);

    let mut merged: Vec<Offsets> = Vec::with_capacity(offsets.len());
    for offset in offsets.drain(..) {
        if let Some(last) = merged.last_mut() {
            let last_end = last.start as u64 + last.length as u64;
            if offset.start as u64 <= last_end {
                let this_end = offset.start as u64 + offset.length as u64;
                if this_end > last_end {
                    last.length = (this_end - last.start as u64) as u32;
                }
                continue;
            }
        }
        merged.push(offset);
    }
    *offsets = merged;
}

/// Compares `a` and `b`, skipping the `ignored` ranges.
/// Both have the same length. The ranges are sorted and merged.
fn matches_outside(a: &[u8], b: &[u8], ignored: &[Offsets]) -> bool {
    let mut left = 0;
    for offset in ignored {
        let right = (offset.start as usize).min(a.len());
        if a[left..right] != b[left..right] {
            return false;
        }
        left = (right + offset.length as usize).min(a.len()).max(left);
    }
    a[left..] == b[left..]
}

/// Returns whether `a` and `b` are the same contract. A file compiled under several profiles or
/// compiler versions has one artifact per build, named with a `.<profile>` or `.<version>` suffix.
fn is_same_contract(a: &ArtifactId, b: &ArtifactId) -> bool {
    a.source == b.source && a.name.split('.').next() == b.name.split('.').next()
}

/// Returns where the runtime code `runtime` starts in `code`, and the range of the metadata that
/// ends the runtime code, read from the length the compiler appends.
fn runtime_metadata(runtime: &[u8], code: &[u8]) -> Option<(usize, Offsets)> {
    let metadata = find_solc_metadata(runtime)?;
    let start = memmem::find(code, runtime)?;
    let offsets = Offsets { start: (start + metadata.start) as u32, length: metadata.len() as u32 };
    Some((start, offsets))
}

/// Returns the range of the metadata that ends the Solidity code `code`, without its length.
/// Solidity encodes the metadata as a CBOR map. Code built with `cbor_metadata = false` can end
/// with bytes that decode as another CBOR value, and those bytes are code.
fn find_solc_metadata(code: &[u8]) -> Option<Range<usize>> {
    let metadata = find_metadata(code)?;
    matches!(ciborium::from_reader(&code[metadata.clone()]), Ok(ciborium::Value::Map(_)))
        .then_some(metadata)
}

/// How deployed-code lookups handle exact matches of several contracts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExactTies {
    /// Takes the first preferred match, else the first match.
    First,
    /// Returns nothing if more than one contract matches.
    Unique,
    /// Reports ambiguity if several preferred contracts match, or none is preferred and several
    /// match.
    Reject,
}

impl From<CompactBytecode> for BytecodeData {
    fn from(bytecode: CompactBytecode) -> Self {
        Self {
            object: Some(bytecode.object),
            link_references: bytecode.link_references,
            immutable_references: BTreeMap::new(),
        }
    }
}

impl From<CompactDeployedBytecode> for BytecodeData {
    fn from(bytecode: CompactDeployedBytecode) -> Self {
        let (object, link_references) = if let Some(compact) = bytecode.bytecode {
            (Some(compact.object), compact.link_references)
        } else {
            (None, BTreeMap::new())
        };
        Self { object, link_references, immutable_references: bytecode.immutable_references }
    }
}

/// Container for commonly used contract data.
#[derive(Debug)]
pub struct ContractData {
    /// Contract name.
    pub name: String,
    /// Contract ABI.
    pub abi: JsonAbi,
    /// Contract creation code.
    pub bytecode: Option<BytecodeData>,
    /// Contract runtime code.
    pub deployed_bytecode: Option<BytecodeData>,
    /// Contract storage layout, if available.
    pub storage_layout: Option<Arc<StorageLayout>>,
}

impl ContractData {
    /// Returns reference to bytes of contract creation code, if present.
    pub fn bytecode(&self) -> Option<&Bytes> {
        self.bytecode.as_ref()?.bytes().filter(|b| !b.is_empty())
    }

    /// Returns reference to bytes of contract deployed code, if present.
    pub fn deployed_bytecode(&self) -> Option<&Bytes> {
        self.deployed_bytecode.as_ref()?.bytes().filter(|b| !b.is_empty())
    }

    /// Returns the bytecode without placeholders, if present.
    pub fn bytecode_without_placeholders(&self) -> Option<Bytes> {
        strip_bytecode_placeholders(self.bytecode.as_ref()?.object.as_ref()?)
    }

    /// Returns the deployed bytecode without placeholders, if present.
    pub fn deployed_bytecode_without_placeholders(&self) -> Option<Bytes> {
        strip_bytecode_placeholders(self.deployed_bytecode.as_ref()?.object.as_ref()?)
    }

    /// Returns whether this is a Solidity library, from the call protection the compiler emits:
    /// a `library_deploy_address` immutable under the IR pipeline, or a `PUSH20` prefix otherwise.
    pub fn is_library(&self) -> bool {
        let Some(deployed_bytecode) = &self.deployed_bytecode else { return false };
        deployed_bytecode.immutable_references.contains_key(LIBRARY_DEPLOY_ADDRESS_IMMUTABLE)
            || deployed_bytecode.object.as_ref().is_some_and(has_call_protection)
    }
}

/// Builder for creating a `ContractsByArtifact` instance, optionally including storage layouts
/// from project compile output.
pub struct ContractsByArtifactBuilder<'a> {
    /// All compiled artifact bytecodes (borrowed).
    artifacts: BTreeMap<ArtifactId, CompactContractBytecodeCow<'a>>,
    /// Optionally collected storage layouts for matching artifact IDs.
    storage_layouts: BTreeMap<ArtifactId, StorageLayout>,
}

impl<'a> ContractsByArtifactBuilder<'a> {
    /// Creates a new builder from artifacts with present bytecode iterator.
    pub fn new(
        artifacts: impl IntoIterator<Item = (ArtifactId, CompactContractBytecodeCow<'a>)>,
    ) -> Self {
        Self { artifacts: artifacts.into_iter().collect(), storage_layouts: BTreeMap::new() }
    }

    /// Add storage layouts from the given `ProjectCompileOutput` to known artifacts.
    pub fn with_output(self, output: &ProjectCompileOutput, base: &Path) -> Self {
        self.with_storage_layouts(output.artifact_ids().filter_map(|(id, artifact)| {
            artifact
                .storage_layout
                .as_ref()
                .map(|layout| (id.with_stripped_file_prefixes(base), layout.clone()))
        }))
    }

    /// Add storage layouts.
    pub fn with_storage_layouts(
        mut self,
        layouts: impl IntoIterator<Item = (ArtifactId, StorageLayout)>,
    ) -> Self {
        self.storage_layouts.extend(layouts);
        self
    }

    /// Builds `ContractsByArtifact`.
    pub fn build(self) -> ContractsByArtifact {
        let map = self
            .artifacts
            .into_iter()
            .filter_map(|(id, artifact)| {
                let name = id.name.clone();
                let CompactContractBytecodeCow { abi, bytecode, deployed_bytecode } = artifact;

                Some((
                    id.clone(),
                    ContractData {
                        name,
                        abi: abi?.into_owned(),
                        bytecode: bytecode.map(|b| b.into_owned().into()),
                        deployed_bytecode: deployed_bytecode.map(|b| b.into_owned().into()),
                        storage_layout: self.storage_layouts.get(&id).map(|l| Arc::new(l.clone())),
                    },
                ))
            })
            .collect();

        ContractsByArtifact(Arc::new(map))
    }
}

type ArtifactWithContractRef<'a> = (&'a ArtifactId, &'a ContractData);

/// Wrapper type that maps an artifact to a contract ABI and bytecode.
#[derive(Clone, Default, Debug)]
pub struct ContractsByArtifact(Arc<BTreeMap<ArtifactId, ContractData>>);

impl ContractsByArtifact {
    /// Creates a new instance by collecting all artifacts with present bytecode from an iterator.
    pub fn new(artifacts: impl IntoIterator<Item = (ArtifactId, CompactContractBytecode)>) -> Self {
        let map = artifacts
            .into_iter()
            .filter_map(|(id, artifact)| {
                let name = id.name.clone();
                let CompactContractBytecode { abi, bytecode, deployed_bytecode } = artifact;
                Some((
                    id,
                    ContractData {
                        name,
                        abi: abi?,
                        bytecode: bytecode.map(Into::into),
                        deployed_bytecode: deployed_bytecode.map(Into::into),
                        storage_layout: None,
                    },
                ))
            })
            .collect();
        Self(Arc::new(map))
    }

    /// Clears all contracts.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Finds a contract which has a similar bytecode as `code`.
    pub fn find_by_creation_code(&self, code: &[u8]) -> Option<ArtifactWithContractRef<'_>> {
        self.find_by_code(code, 0.1, true, ContractData::bytecode)
    }

    /// Finds the first artifact whose nonempty creation bytecode is a prefix of `code`.
    /// Unlike [`matches_contract_creation`], this does not validate the trailing constructor data.
    pub fn find_by_creation_code_prefix(&self, code: &[u8]) -> Option<ArtifactWithContractRef<'_>> {
        self.iter().find(|(_, contract)| {
            contract.bytecode().is_some_and(|bytecode| code.starts_with(bytecode))
        })
    }

    /// Finds the artifact whose creation code starts the init code `code`, which may be followed
    /// by constructor arguments.
    /// Library addresses are skipped, so unlinked artifacts match. The longest creation code wins,
    /// and nothing is returned if several contracts share it.
    /// If nothing matches, metadata located from the artifacts is skipped too, and only one
    /// contract may match.
    pub fn find_by_creation_code_prefix_unlinked(
        &self,
        code: &[u8],
    ) -> Option<ArtifactWithContractRef<'_>> {
        // Artifacts that fit in `code`, with their library address ranges.
        let candidates = || {
            self.iter().filter_map(move |(id, contract)| {
                let bytecode = contract.bytecode.as_ref()?;
                let object = bytecode.object.as_ref()?;
                let code = code.get(..object_len(object)).filter(|code| !code.is_empty())?;
                let creation = strip_bytecode_placeholders(object)?;
                let mut ignored = bytecode
                    .link_references
                    .values()
                    .flat_map(|libraries| libraries.values())
                    .flatten()
                    .cloned()
                    .collect::<Vec<_>>();
                normalize_offsets(&mut ignored);
                Some(((id, contract), code, creation, ignored))
            })
        };

        // Skips library addresses only. A shorter match would take part of the init code as
        // constructor arguments.
        let mut longest = Vec::new();
        for (artifact, code, creation, ignored) in candidates() {
            if !matches_outside(&creation, code, &ignored) {
                continue;
            }
            match longest.first().map(|(_, len)| code.len().cmp(len)) {
                Some(Ordering::Less) => {}
                Some(Ordering::Equal) => longest.push((artifact, code.len())),
                _ => longest = vec![(artifact, code.len())],
            }
        }
        if let Some(&(artifact, _)) = longest.first() {
            return longest
                .iter()
                .all(|((id, _), _)| is_same_contract(id, artifact.0))
                .then_some(artifact);
        }

        // Skips library addresses and metadata, located from the artifacts rather than from bytes
        // that look like metadata, which a `PUSH` constant can hold.
        let mut partial =
            candidates().filter_map(|((id, contract), code, creation, mut ignored)| {
                // Without metadata in the runtime code, the build has none to skip.
                let runtime = contract.deployed_bytecode_without_placeholders()?;
                find_solc_metadata(&runtime)?;
                // A constructor that returns other code, e.g. from assembly, drops its own runtime
                // code.
                let own = runtime_metadata(&runtime, &creation);
                // Constructor code holds no metadata. Comparing it first skips the search for
                // embedded contracts in code that differs anyway.
                if let Some((runtime, _)) = own
                    && !matches_outside(&creation[..runtime], &code[..runtime], &ignored)
                {
                    return None;
                }
                ignored.extend(own.map(|(_, offsets)| offsets));
                ignored.extend(self.embedded_metadata(id, &creation));
                normalize_offsets(&mut ignored);
                matches_outside(&creation, code, &ignored).then_some((id, contract))
            });
        let artifact = partial.next()?;
        partial.all(|(id, _)| is_same_contract(id, artifact.0)).then_some(artifact)
    }

    /// Returns the metadata ranges of contracts whose code is embedded in `code`, the code of
    /// `id`, including the contracts those embed. `new C()` and `type(C).creationCode` embed the
    /// creation code, `type(C).runtimeCode` the runtime code.
    fn embedded_metadata(&self, id: &ArtifactId, code: &[u8]) -> Vec<Offsets> {
        // Only the compiler version and profile set the bytes. An incremental build keeps the
        // artifacts of unchanged files from an earlier build, so the build id can differ.
        let compiled_alike =
            |other: &ArtifactId| other.version == id.version && other.profile == id.profile;
        let mut offsets = Vec::new();
        for (other, contract) in self.iter().filter(|(other, _)| compiled_alike(other)) {
            // Where the creation code is embedded. Its runtime code there is found by recursing
            // into it, unless the constructor returns other code.
            let mut creations = Vec::<Range<usize>>::new();
            let objects = [(&contract.bytecode, true), (&contract.deployed_bytecode, false)];
            for (bytecode, is_creation) in objects {
                // Only shorter code fits, which also excludes `code` itself and ends the
                // recursion. The length is checked first, since stripping copies the code.
                if let Some(object) =
                    bytecode.as_ref().and_then(|bytecode| bytecode.object.as_ref())
                    && (1..code.len()).contains(&object_len(object))
                    && let Some(embedded) = strip_bytecode_placeholders(object)
                    && let starts = memmem::find_iter(code, &embedded)
                        .filter(|start| !creations.iter().any(|creation| creation.contains(start)))
                        .collect::<Vec<_>>()
                    && !starts.is_empty()
                {
                    let mut ranges = self.embedded_metadata(other, &embedded);
                    if is_creation {
                        creations.extend(starts.iter().map(|&start| start..start + embedded.len()));
                    } else if let Some(metadata) = find_solc_metadata(&embedded) {
                        ranges.push(Offsets {
                            start: metadata.start as u32,
                            length: metadata.len() as u32,
                        });
                    }
                    for start in starts {
                        offsets.extend(
                            ranges.iter().map(|o| Offsets { start: o.start + start as u32, ..*o }),
                        );
                    }
                }
            }
        }
        offsets
    }

    /// Finds a contract which has a similar deployed bytecode as `code`.
    pub fn find_by_deployed_code(&self, code: &[u8]) -> Option<ArtifactWithContractRef<'_>> {
        self.find_by_code(code, 0.15, false, ContractData::deployed_bytecode)
    }

    /// Finds a contract based on provided bytecode and accepted match score.
    /// If strip constructor args flag is true then removes args from bytecode to compare.
    fn find_by_code(
        &self,
        code: &[u8],
        accepted_score: f64,
        strip_ctor_args: bool,
        get: impl Fn(&ContractData) -> Option<&Bytes>,
    ) -> Option<ArtifactWithContractRef<'_>> {
        self.iter()
            .filter_map(|(id, contract)| {
                get(contract).and_then(|deployed_bytecode| {
                    let mut code = code;
                    if strip_ctor_args && code.len() > deployed_bytecode.len() {
                        // Try to decode ctor args with contract abi.
                        if let Some(constructor) = contract.abi.constructor() {
                            let constructor_args = &code[deployed_bytecode.len()..];
                            if constructor.abi_decode_input(constructor_args).is_ok() {
                                // If we can decode args with current abi then remove args from
                                // code to compare.
                                code = &code[..deployed_bytecode.len()]
                            }
                        }
                    };

                    let score = bytecode_diff_score(deployed_bytecode.as_ref(), code);
                    (score <= accepted_score).then_some((score, (id, contract)))
                })
            })
            .min_by(|(score1, _), (score2, _)| score1.total_cmp(score2))
            .map(|(_, data)| data)
    }

    /// Finds a contract which deployed bytecode exactly matches the given code. Accounts for link
    /// references and immutables.
    pub fn find_by_deployed_code_exact(&self, code: &[u8]) -> Option<ArtifactWithContractRef<'_>> {
        let (exact, partial, _) =
            self.find_by_deployed_code_exact_inner(code, ExactTies::First, |_| true);
        exact.or(partial)
    }

    /// Finds the only contract whose deployed bytecode exactly matches the given code.
    pub fn find_by_deployed_code_exact_unique(
        &self,
        code: &[u8],
    ) -> Option<ArtifactWithContractRef<'_>> {
        self.find_by_deployed_code_exact_inner(code, ExactTies::Unique, |_| false).0
    }

    /// Finds a deployed-code match, preferring exact metadata matches and rejecting ambiguous
    /// exact or partial metadata matches. A single partial match is accepted.
    pub fn find_by_deployed_code_exact_unambiguous(
        &self,
        code: &[u8],
    ) -> Result<Option<ArtifactWithContractRef<'_>>> {
        self.find_by_deployed_code_exact_unambiguous_preferred(code, |_| true)
    }

    /// Same as [`Self::find_by_deployed_code_exact_unambiguous`], preferring artifacts matching
    /// `preferred` only among equally strong matches. Matches are ambiguous only if several are
    /// preferred, or none is and several match.
    pub fn find_by_deployed_code_exact_unambiguous_preferred(
        &self,
        code: &[u8],
        preferred: impl Fn(&ArtifactId) -> bool,
    ) -> Result<Option<ArtifactWithContractRef<'_>>> {
        let (exact, partial, ambiguous) =
            self.find_by_deployed_code_exact_inner(code, ExactTies::Reject, preferred);
        if ambiguous && exact.is_some() {
            eyre::bail!(
                "Multiple local contracts match the deployed bytecode exactly. Specify the contract as <path>:<contract>"
            );
        }
        if ambiguous {
            eyre::bail!(
                "Multiple local contracts match the deployed bytecode with different metadata. Specify the contract as <path>:<contract>"
            );
        }
        Ok(exact.or(partial))
    }

    /// Finds an exact deployed-code match, including metadata. Accounts for link references,
    /// immutables, library call protection, and Vyper's appended immutable data, but does not
    /// accept matches differing only in metadata.
    pub fn find_by_deployed_code_exact_with_metadata(
        &self,
        code: &[u8],
    ) -> Option<ArtifactWithContractRef<'_>> {
        self.find_by_deployed_code_exact_inner(code, ExactTies::First, |_| true).0
    }

    /// Returns the exact match, the partial match, and whether the matches are ambiguous. Only
    /// [`ExactTies::Reject`] reports ambiguity.
    fn find_by_deployed_code_exact_inner(
        &self,
        code: &[u8],
        ties: ExactTies,
        preferred: impl Fn(&ArtifactId) -> bool,
    ) -> (Option<ArtifactWithContractRef<'_>>, Option<ArtifactWithContractRef<'_>>, bool) {
        // Immediately return None if the code is empty.
        if code.is_empty() {
            return (None, None, false);
        }

        let mut partial_match = None;
        let mut exact_match = None;
        // Matching artifacts, and the preferred ones among them.
        let mut exacts = Vec::new();
        let mut preferred_exacts = Vec::new();
        let mut partials = Vec::new();
        let mut preferred_partials = Vec::new();
        for (id, contract) in self.iter() {
            let Some(deployed_bytecode) = &contract.deployed_bytecode else {
                continue;
            };
            let Some(deployed_code) = &deployed_bytecode.object else {
                continue;
            };

            let len = object_len(deployed_code);

            // Vyper artifacts contain the complete runtime, but omit the immutable data
            // appended on deployment. Compare that runtime in full, without treating any of
            // its bytes (or the immutable suffix) as Solidity metadata.
            let is_vyper = id.source.extension().is_some_and(|extension| extension == "vy");
            let code = if is_vyper {
                let Some(runtime) = code.get(..len) else { continue };
                runtime
            } else {
                code
            };
            if len == 0 || len != code.len() {
                continue;
            }

            // Collect ignored offsets by chaining link and immutable references.
            let mut ignored = deployed_bytecode
                .immutable_references
                .values()
                .chain(deployed_bytecode.link_references.values().flat_map(|v| v.values()))
                .flatten()
                .cloned()
                .collect::<Vec<_>>();

            // For libraries solidity adds a call protection prefix to the bytecode. We need to
            // ignore it as it includes library address determined at runtime.
            // See https://docs.soliditylang.org/en/latest/contracts.html#call-protection-for-libraries and
            // https://github.com/NomicFoundation/hardhat/blob/af7807cf38842a4f56e7f4b966b806e39631568a/packages/hardhat-verify/src/internal/solc/bytecode.ts#L172
            if !is_vyper && has_call_protection(deployed_code) {
                ignored.push(Offsets { start: 1, length: 20 });
            }

            let metadata_start = if is_vyper { None } else { find_metadata_start(code) };

            // Keep the trailing CBOR length in the comparison: it is read from `code`, so ignoring
            // it would let crafted code declare arbitrary bytes as metadata.
            if let Some(metadata) = metadata_start {
                ignored.push(Offsets {
                    start: metadata as u32,
                    length: (code.len() - 2 - metadata) as u32,
                });
            }

            // Merge ranges from independent sources before slicing between them.
            normalize_offsets(&mut ignored);

            let Some(deployed_code) = strip_bytecode_placeholders(deployed_code) else { continue };
            if !matches_outside(&deployed_code, code, &ignored) {
                continue;
            }

            let matches_metadata =
                metadata_start.is_none_or(|metadata| deployed_code[metadata..] == code[metadata..]);

            let is_preferred = preferred(id);
            if matches_metadata {
                if ties == ExactTies::Unique
                    && exact_match.is_some_and(|(first, _)| !is_same_contract(first, id))
                {
                    return (None, None, false);
                }
                if exact_match.is_none() || is_preferred && preferred_exacts.is_empty() {
                    exact_match = Some((id, contract));
                }
                if ties == ExactTies::First && is_preferred {
                    return (exact_match, None, false);
                }
                exacts.push(id);
                if is_preferred {
                    preferred_exacts.push(id);
                }
            } else {
                partials.push(id);
                if is_preferred {
                    preferred_partials.push(id);
                }
                if is_preferred || partial_match.is_none_or(|(id, _)| !preferred(id)) {
                    partial_match = Some((id, contract));
                }
            }
        }

        // Exact matches beat partial ones, and preferred matches, if any, are the only candidates.
        let (matches, preferred_matches) = if exact_match.is_some() {
            (exacts, preferred_exacts)
        } else {
            (partials, preferred_partials)
        };
        let candidates = if preferred_matches.is_empty() { matches } else { preferred_matches };
        let ambiguous = ties == ExactTies::Reject
            && candidates.iter().any(|id| !is_same_contract(id, candidates[0]));
        (exact_match, partial_match, ambiguous)
    }

    /// Finds a contract which has the same contract name or identifier as `id`. If more than one is
    /// found, return error.
    pub fn find_by_name_or_identifier(
        &self,
        id: &str,
    ) -> Result<Option<ArtifactWithContractRef<'_>>> {
        let mut iter =
            self.iter().filter(|(artifact, _)| artifact.name == id || artifact.identifier() == id);
        let first = iter.next();
        if first.is_some() && iter.next().is_some() {
            eyre::bail!("{id} has more than one implementation.");
        }

        Ok(first)
    }

    /// Flattens the contracts into functions, events and errors.
    pub fn flatten(&self) -> (BTreeMap<Selector, Function>, BTreeMap<B256, Event>, JsonAbi) {
        let mut funcs = BTreeMap::new();
        let mut events = BTreeMap::new();
        let mut errors_abi = JsonAbi::new();
        for contract in self.values() {
            for func in contract.abi.functions() {
                funcs.insert(func.selector(), func.clone());
            }
            for event in contract.abi.events() {
                events.insert(event.selector(), event.clone());
            }
            for error in contract.abi.errors() {
                errors_abi.errors.entry(error.name.clone()).or_default().push(error.clone());
            }
        }
        (funcs, events, errors_abi)
    }
}

impl From<ProjectCompileOutput> for ContractsByArtifact {
    fn from(value: ProjectCompileOutput) -> Self {
        Self::new(value.into_artifacts().map(|(id, ar)| {
            (
                id,
                CompactContractBytecode {
                    abi: ar.abi,
                    bytecode: ar.bytecode,
                    deployed_bytecode: ar.deployed_bytecode,
                },
            )
        }))
    }
}

impl Deref for ContractsByArtifact {
    type Target = BTreeMap<ArtifactId, ContractData>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Wrapper type that maps an address to a contract identifier and contract ABI.
pub type ContractsByAddress = BTreeMap<Address, (String, JsonAbi)>;

/// Very simple fuzzy matching of contract bytecode.
///
/// Returns a value between `0.0` (identical) and `1.0` (completely different).
/// Returns whether `creation_code` is exactly this contract's linked creation bytecode followed by
/// a complete, canonically encoded constructor argument tuple.
pub fn matches_contract_creation(contract: &ContractData, creation_code: &[u8]) -> bool {
    let Some(bytecode) = contract.bytecode() else { return false };
    let Some(arguments) = creation_code.strip_prefix(bytecode.as_ref()) else { return false };
    match contract.abi.constructor() {
        Some(constructor) => constructor
            .abi_decode_input(arguments)
            .ok()
            .and_then(|values| constructor.abi_encode_input(&values).ok())
            .is_some_and(|encoded| encoded == arguments),
        None => arguments.is_empty(),
    }
}

pub fn bytecode_diff_score<'a>(mut a: &'a [u8], mut b: &'a [u8]) -> f64 {
    // Make sure `a` is the longer one.
    if a.len() < b.len() {
        std::mem::swap(&mut a, &mut b);
    }

    // Account for different lengths.
    let mut n_different_bytes = a.len() - b.len();

    // If the difference is more than 32 bytes and more than 10% of the total length,
    // we assume the bytecodes are completely different.
    // This is a simple heuristic to avoid checking every byte when the lengths are very different.
    // 32 is chosen to be a reasonable minimum as it's the size of metadata hashes and one EVM word.
    if n_different_bytes > 32 && n_different_bytes * 10 > a.len() {
        return 1.0;
    }

    // Count different bytes.
    // SAFETY: `a` is longer than `b`.
    n_different_bytes += unsafe { count_different_bytes(a, b) };

    n_different_bytes as f64 / a.len() as f64
}

/// Returns the amount of different bytes between two slices.
///
/// # Safety
///
/// `a` must be at least as long as `b`.
const unsafe fn count_different_bytes(a: &[u8], b: &[u8]) -> usize {
    // This could've been written as `std::iter::zip(a, b).filter(|(x, y)| x != y).count()`,
    // however this function is very hot, and has been written to be as primitive as
    // possible for lower optimization levels.

    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let len = b.len();

    let mut sum = 0;
    let mut i = 0;
    while i < len {
        // SAFETY: `a` is at least as long as `b`, and `i` is in bound of `b`.
        sum += unsafe { *a_ptr.add(i) != *b_ptr.add(i) } as usize;
        i += 1;
    }
    sum
}

/// Returns contract name for a given contract identifier.
///
/// Artifact/Contract identifier can take the following form:
/// `<artifact file name>:<contract name>`, the `artifact file name` is the name of the json file of
/// the contract's artifact and the contract name is the name of the solidity contract, like
/// `SafeTransferLibTest.json:SafeTransferLibTest`
///
/// This returns the `contract name` part
///
/// # Example
///
/// ```
/// use foundry_common::*;
/// assert_eq!(
///     "SafeTransferLibTest",
///     get_contract_name("SafeTransferLibTest.json:SafeTransferLibTest")
/// );
/// ```
pub fn get_contract_name(id: &str) -> &str {
    id.rsplit(':').next().unwrap_or(id)
}

/// This returns the `file name` part, See [`get_contract_name`]
///
/// # Example
///
/// ```
/// use foundry_common::*;
/// assert_eq!(
///     "SafeTransferLibTest.json",
///     get_file_name("SafeTransferLibTest.json:SafeTransferLibTest")
/// );
/// ```
pub fn get_file_name(id: &str) -> &str {
    id.split(':').next().unwrap_or(id)
}

/// Helper function to convert CompactContractBytecode ~> ContractBytecodeSome
pub fn compact_to_contract(contract: CompactContractBytecode) -> Result<ContractBytecodeSome> {
    Ok(ContractBytecodeSome {
        abi: contract.abi.ok_or_else(|| eyre::eyre!("No contract abi"))?,
        bytecode: contract.bytecode.ok_or_else(|| eyre::eyre!("No contract bytecode"))?.into(),
        deployed_bytecode: contract
            .deployed_bytecode
            .ok_or_else(|| eyre::eyre!("No contract deployed bytecode"))?
            .into(),
    })
}

/// Returns the canonicalized target path for the given identifier.
pub fn find_target_path(project: &Project, identifier: &PathOrContractInfo) -> Result<PathBuf> {
    match identifier {
        PathOrContractInfo::Path(path) => Ok(canonicalized(project.root().join(path))),
        PathOrContractInfo::ContractInfo(info) => {
            if let Some(path) = info.path.as_ref() {
                let path = canonicalized(project.root().join(path));
                if !path.is_file() {
                    eyre::bail!(
                        "Could not find source file for contract `{}` at {}",
                        info.name,
                        path.strip_prefix(project.root()).unwrap_or(&path).display()
                    );
                }
                return Ok(path);
            }
            // If ContractInfo.path hasn't been provided we try to find the contract using the name.
            // This will fail if projects have multiple contracts with the same name. In that case,
            // path must be specified.
            let path = project.find_contract_path(&info.name)?;
            Ok(path)
        }
    }
}

/// Returns the target artifact given the path and name.
pub fn find_matching_contract_artifact(
    output: &mut ProjectCompileOutput,
    target_path: &Path,
    target_name: Option<&str>,
) -> eyre::Result<ConfigurableContractArtifact> {
    if let Some(name) = target_name {
        if let Some(artifact) = output.remove(target_path, name) {
            return Ok(artifact);
        }

        let target_path = canonicalized(target_path);
        let matching_source = output.artifact_ids().find_map(|(id, _artifact)| {
            (id.name == name && canonicalized(&id.source) == target_path).then(|| id.source.clone())
        });

        matching_source
            .and_then(|source| output.remove(&source, name))
            .ok_or_eyre(format!("Could not find artifact `{name}` in the compiled artifacts"))
    } else {
        let possible_targets = output
            .artifact_ids()
            .filter(|(id, _artifact)| id.source == target_path)
            .collect::<Vec<_>>();

        if possible_targets.is_empty() {
            eyre::bail!(
                "Could not find artifact linked to source `{target_path:?}` in the compiled artifacts"
            );
        }

        let (target_id, target_artifact) = possible_targets[0].clone();
        if possible_targets.len() == 1 {
            return Ok(target_artifact.clone());
        }

        // If all artifact_ids in `possible_targets` have the same name (without ".", indicates
        // additional compiler profiles), it means that there are multiple contracts in the
        // same file.
        if !target_id.name.contains('.')
            && possible_targets.iter().any(|(id, _)| id.name != target_id.name)
        {
            eyre::bail!(
                "Multiple contracts found in the same file, please specify the target <path>:<contract> or <contract>"
            );
        }

        // Otherwise, we're dealing with additional compiler profiles wherein `id.source` is the
        // same but `id.path` is different.
        let artifact = possible_targets
            .iter()
            .find_map(|(id, artifact)| (id.profile == "default").then_some(*artifact))
            .unwrap_or(target_artifact);

        Ok(artifact.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_dyn_abi::DynSolValue;
    use alloy_primitives::U256;
    use semver::Version;

    fn deployed_artifact(name: &str, code: Bytes) -> (ArtifactId, CompactContractBytecode) {
        deployed_artifact_with_immutables(name, code, Default::default())
    }

    fn deployed_artifact_with_immutables(
        name: &str,
        code: Bytes,
        immutable_references: BTreeMap<String, Vec<Offsets>>,
    ) -> (ArtifactId, CompactContractBytecode) {
        (
            ArtifactId {
                path: format!("out/{name}.json").into(),
                name: name.to_owned(),
                source: format!("src/{name}.sol").into(),
                version: Version::new(0, 8, 30),
                build_id: String::new(),
                profile: "default".to_owned(),
            },
            CompactContractBytecode {
                abi: Some(Default::default()),
                bytecode: None,
                deployed_bytecode: Some(CompactDeployedBytecode {
                    bytecode: Some(CompactBytecode {
                        object: BytecodeObject::Bytecode(code),
                        source_map: None,
                        link_references: Default::default(),
                        coverage_aliases: Vec::new(),
                        ethdebug: None,
                    }),
                    immutable_references,
                }),
            },
        )
    }

    fn creation_artifact(
        name: &str,
        object: BytecodeObject,
        link_references: BTreeMap<String, BTreeMap<String, Vec<Offsets>>>,
    ) -> (ArtifactId, CompactContractBytecode) {
        let (id, mut artifact) = deployed_artifact(name, Bytes::new());
        artifact.bytecode = Some(CompactBytecode {
            object,
            source_map: None,
            link_references,
            coverage_aliases: Vec::new(),
            ethdebug: None,
        });
        (id, artifact)
    }

    /// Artifact with creation code `creation` and runtime code `runtime`.
    fn contract_artifact(
        name: &str,
        creation: Bytes,
        runtime: Bytes,
    ) -> (ArtifactId, CompactContractBytecode) {
        let (id, mut artifact) = deployed_artifact(name, runtime);
        artifact.bytecode = Some(CompactBytecode {
            object: BytecodeObject::Bytecode(creation),
            source_map: None,
            link_references: Default::default(),
            coverage_aliases: Vec::new(),
            ethdebug: None,
        });
        (id, artifact)
    }

    /// Runtime code `body`, then CBOR metadata whose IPFS hash is `hash` repeated 34 times.
    fn runtime_with_metadata(body: &[u8], hash: u8) -> Bytes {
        [body, &[0xa1, 0x64], b"ipfs", &[0x58, 0x22], &[hash; 34], &[0x00, 0x2a]].concat().into()
    }

    #[test]
    fn exact_creation_match_requires_canonical_constructor_suffix() {
        let abi = JsonAbi::parse(["constructor(uint256 value)"]).unwrap();
        let bytecode = Bytes::from_static(&[0x60, 0x00]);
        let contract = ContractData {
            name: "C".to_owned(),
            abi,
            bytecode: Some(BytecodeData {
                object: Some(BytecodeObject::Bytecode(bytecode.clone())),
                link_references: BTreeMap::new(),
                immutable_references: BTreeMap::new(),
            }),
            deployed_bytecode: None,
            storage_layout: None,
        };
        let arguments = contract
            .abi
            .constructor()
            .unwrap()
            .abi_encode_input(&[DynSolValue::Uint(U256::ONE, 256)])
            .unwrap();
        let creation = [bytecode.as_ref(), &arguments].concat();

        assert!(matches_contract_creation(&contract, &creation));
        assert!(!matches_contract_creation(&contract, &creation[..creation.len() - 1]));
        assert!(!matches_contract_creation(&contract, &[creation, vec![0]].concat()));
    }

    #[test]
    fn bytecode_diffing() {
        assert_eq!(bytecode_diff_score(b"a", b"a"), 0.0);
        assert_eq!(bytecode_diff_score(b"a", b"b"), 1.0);

        let a_100 = &b"a".repeat(100)[..];
        assert_eq!(bytecode_diff_score(a_100, &b"b".repeat(100)), 1.0);
        assert_eq!(bytecode_diff_score(a_100, &b"b".repeat(99)), 1.0);
        assert_eq!(bytecode_diff_score(a_100, &b"b".repeat(101)), 1.0);
        assert_eq!(bytecode_diff_score(a_100, &b"b".repeat(120)), 1.0);
        assert_eq!(bytecode_diff_score(a_100, &b"b".repeat(1000)), 1.0);

        let a_99 = &b"a".repeat(99)[..];
        assert!(bytecode_diff_score(a_100, a_99) <= 0.01);
    }

    #[test]
    fn find_by_deployed_code_exact_with_empty_deployed() {
        let contracts = ContractsByArtifact::new(vec![]);

        assert!(contracts.find_by_deployed_code_exact(&[]).is_none());
    }

    #[test]
    fn find_by_deployed_code_exact_unique_rejects_ambiguity() {
        let code = Bytes::from_static(&[0x60, 0x00]);
        let contracts = ContractsByArtifact::new([
            deployed_artifact("A", code.clone()),
            deployed_artifact("B", code.clone()),
        ]);

        assert!(contracts.find_by_deployed_code_exact_unique(&code).is_none());
        assert_eq!(contracts.find_by_deployed_code_exact_with_metadata(&code).unwrap().0.name, "A");

        let contracts = ContractsByArtifact::new([deployed_artifact("A", code.clone())]);
        assert_eq!(contracts.find_by_deployed_code_exact_unique(&code).unwrap().0.name, "A");
    }

    #[test]
    fn find_by_deployed_code_exact_unique_rejects_partial_metadata_match() {
        let artifact_code = Bytes::from_static(&[0x60, 0x00, 0xa0, 0x00, 0x01]);
        let deployed_code = Bytes::from_static(&[0x60, 0x00, 0xf6, 0x00, 0x01]);
        let contracts = ContractsByArtifact::new([deployed_artifact("A", artifact_code)]);

        assert!(contracts.find_by_deployed_code_exact(&deployed_code).is_some());
        assert!(contracts.find_by_deployed_code_exact_unique(&deployed_code).is_none());
        assert!(contracts.find_by_deployed_code_exact_with_metadata(&deployed_code).is_none());
    }

    #[test]
    fn find_by_deployed_code_exact_unambiguous_preserves_single_partial() {
        let artifact_code = Bytes::from_static(&[0x60, 0x00, 0xa0, 0x00, 0x01]);
        let deployed_code = Bytes::from_static(&[0x60, 0x00, 0xf6, 0x00, 0x01]);
        let contracts = ContractsByArtifact::new([deployed_artifact("A", artifact_code)]);

        assert_eq!(
            contracts
                .find_by_deployed_code_exact_unambiguous(&deployed_code)
                .unwrap()
                .unwrap()
                .0
                .name,
            "A"
        );
        assert!(contracts.find_by_deployed_code_exact_unambiguous(&[0x00]).unwrap().is_none());
    }

    #[test]
    fn find_by_deployed_code_exact_unambiguous_prefers_exact_over_ambiguous_partial() {
        let partial_code = Bytes::from_static(&[0x60, 0x00, 0xa0, 0x00, 0x01]);
        let deployed_code = Bytes::from_static(&[0x60, 0x00, 0xf6, 0x00, 0x01]);
        for exact_name in ["A", "Z"] {
            let contracts = ContractsByArtifact::new([
                deployed_artifact("B", partial_code.clone()),
                deployed_artifact("C", partial_code.clone()),
            ]);
            assert!(contracts.find_by_deployed_code_exact(&deployed_code).is_some());
            assert!(contracts.find_by_deployed_code_exact_unique(&deployed_code).is_none());
            assert_eq!(
                contracts
                    .find_by_deployed_code_exact_unambiguous(&deployed_code)
                    .unwrap_err()
                    .to_string(),
                "Multiple local contracts match the deployed bytecode with different metadata. Specify the contract as <path>:<contract>"
            );
            // A single preferred partial match isn't ambiguous.
            assert_eq!(
                contracts
                    .find_by_deployed_code_exact_unambiguous_preferred(&deployed_code, |id| {
                        id.name == "C"
                    })
                    .unwrap()
                    .unwrap()
                    .0
                    .name,
                "C"
            );

            let contracts = ContractsByArtifact::new([
                deployed_artifact(exact_name, deployed_code.clone()),
                deployed_artifact("B", partial_code.clone()),
                deployed_artifact("C", partial_code.clone()),
            ]);
            assert_eq!(
                contracts
                    .find_by_deployed_code_exact_unambiguous(&deployed_code)
                    .unwrap()
                    .unwrap()
                    .0
                    .name,
                exact_name
            );
        }
    }

    // Contracts that differ only in constructors share a runtime with `bytecode_hash = "none"`.
    #[test]
    fn find_by_deployed_code_exact_unambiguous_rejects_exact_ties() {
        let code = Bytes::from_static(&[0x60, 0x00, 0xf6, 0x00, 0x01]);
        let contracts = ContractsByArtifact::new([
            deployed_artifact("A", code.clone()),
            deployed_artifact("B", code.clone()),
        ]);
        assert_eq!(contracts.find_by_deployed_code_exact(&code).unwrap().0.name, "A");
        assert!(contracts.find_by_deployed_code_exact_unique(&code).is_none());
        let exact_tie = "Multiple local contracts match the deployed bytecode exactly. Specify the contract as <path>:<contract>";
        assert_eq!(
            contracts.find_by_deployed_code_exact_unambiguous(&code).unwrap_err().to_string(),
            exact_tie
        );
        // A single preferred match settles the tie.
        assert_eq!(
            contracts
                .find_by_deployed_code_exact_unambiguous_preferred(&code, |id| id.name == "B")
                .unwrap()
                .unwrap()
                .0
                .name,
            "B"
        );
        // Several preferred matches don't.
        assert_eq!(
            contracts
                .find_by_deployed_code_exact_unambiguous_preferred(&code, |_| true)
                .unwrap_err()
                .to_string(),
            exact_tie
        );
    }

    /// Tests an immutable reference within a library call-protection prefix.
    #[test]
    fn find_by_deployed_code_exact_handles_overlapping_ignored_ranges() {
        // Call-protection prefix covering [1, 21).
        let mut code = vec![0x73u8];
        code.extend(std::iter::repeat_n(0u8, 20));
        // Bytes matched after the ignored range.
        code.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        let code = Bytes::from(code);

        // Immutable reference [5, 8) lies within [1, 21).
        let immutable_references =
            BTreeMap::from([("someImmutable".to_string(), vec![Offsets { start: 5, length: 3 }])]);

        let contracts = ContractsByArtifact::new([deployed_artifact_with_immutables(
            "LibWithEarlyImmutable",
            code.clone(),
            immutable_references,
        )]);

        // The overlap must not panic or prevent a match.
        assert!(contracts.find_by_deployed_code_exact(&code).is_some());
    }

    #[test]
    fn find_by_deployed_code_exact_rejects_forged_metadata_length() {
        // `PUSH1 0 PUSH1 1` followed by one byte of CBOR metadata and its length.
        let contracts = ContractsByArtifact::new([deployed_artifact(
            "A",
            Bytes::from_static(&[0x60, 0x00, 0x60, 0x01, 0xa0, 0x00, 0x01]),
        )]);

        // Different metadata with the same length is still a partial match.
        assert!(
            contracts
                .find_by_deployed_code_exact(&[0x60, 0x00, 0x60, 0x01, 0xf6, 0x00, 0x01])
                .is_some()
        );
        // A forged length that declares modified code as metadata is not.
        assert!(
            contracts
                .find_by_deployed_code_exact(&[0x60, 0x00, 0x60, 0x02, 0xa0, 0x00, 0x04])
                .is_none()
        );
    }

    #[test]
    fn normalize_offsets_merges_overlaps_and_adjacency() {
        // Contained overlap.
        let mut offsets = vec![Offsets { start: 1, length: 20 }, Offsets { start: 5, length: 3 }];
        normalize_offsets(&mut offsets);
        assert_eq!(offsets, vec![Offsets { start: 1, length: 20 }]);

        // Extending overlap.
        let mut offsets = vec![Offsets { start: 1, length: 20 }, Offsets { start: 15, length: 15 }];
        normalize_offsets(&mut offsets);
        assert_eq!(offsets, vec![Offsets { start: 1, length: 29 }]);

        // Adjacent ranges.
        let mut offsets = vec![Offsets { start: 1, length: 20 }, Offsets { start: 21, length: 4 }];
        normalize_offsets(&mut offsets);
        assert_eq!(offsets, vec![Offsets { start: 1, length: 24 }]);

        // Disjoint ranges.
        let mut offsets = vec![Offsets { start: 1, length: 5 }, Offsets { start: 10, length: 5 }];
        normalize_offsets(&mut offsets);
        assert_eq!(
            offsets,
            vec![Offsets { start: 1, length: 5 }, Offsets { start: 10, length: 5 }]
        );

        // Unsorted ranges.
        let mut offsets = vec![Offsets { start: 10, length: 5 }, Offsets { start: 1, length: 5 }];
        normalize_offsets(&mut offsets);
        assert_eq!(
            offsets,
            vec![Offsets { start: 1, length: 5 }, Offsets { start: 10, length: 5 }]
        );
    }

    #[test]
    fn find_by_creation_code_prefix_unlinked_ignores_link_references() {
        let placeholder = "__$cd0f7ab2619b21d3f308b141f54cff3989$__";
        let object = BytecodeObject::Unlinked(format!("600073{placeholder}6001"));
        let link_references = BTreeMap::from([(
            "src/A.sol".to_string(),
            BTreeMap::from([("Lib".to_string(), vec![Offsets { start: 3, length: 20 }])]),
        )]);
        let contracts = ContractsByArtifact::new([
            creation_artifact("A", object, link_references),
            creation_artifact(
                "B",
                BytecodeObject::Bytecode(Bytes::from_static(&[0x60, 0x01])),
                Default::default(),
            ),
        ]);

        let linked = [&[0x60, 0x00, 0x73][..], &[0xab; 20], &[0x60, 0x01]].concat();
        assert_eq!(contracts.find_by_creation_code_prefix_unlinked(&linked).unwrap().0.name, "A");
        // Constructor arguments follow the creation code.
        let with_args = [&linked[..], &[0xff; 32]].concat();
        assert_eq!(
            contracts.find_by_creation_code_prefix_unlinked(&with_args).unwrap().0.name,
            "A"
        );
        // Only the linked address may differ.
        let mut changed = linked.clone();
        changed[24] = 0x02;
        assert!(contracts.find_by_creation_code_prefix_unlinked(&changed).is_none());
        assert!(
            contracts.find_by_creation_code_prefix_unlinked(&linked[..linked.len() - 1]).is_none()
        );
    }

    #[test]
    fn find_by_creation_code_prefix_unlinked_accepts_only_unique_metadata_mismatch() {
        let runtime = |hash| runtime_with_metadata(&[0x60, 0x00], hash);
        let creation = |hash| -> Bytes { [&[0x60, 0x01][..], &runtime(hash)].concat().into() };
        let artifact = |name, hash| contract_artifact(name, creation(hash), runtime(hash));
        let code = creation(0x22);

        let contracts = ContractsByArtifact::new([artifact("A", 0x11)]);
        assert_eq!(contracts.find_by_creation_code_prefix_unlinked(&code).unwrap().0.name, "A");

        let contracts = ContractsByArtifact::new([artifact("A", 0x11), artifact("B", 0x33)]);
        assert!(contracts.find_by_creation_code_prefix_unlinked(&code).is_none());

        let contracts = ContractsByArtifact::new([
            artifact("A", 0x11),
            artifact("B", 0x33),
            artifact("C", 0x22),
        ]);
        assert_eq!(contracts.find_by_creation_code_prefix_unlinked(&code).unwrap().0.name, "C");
    }

    // `new` embeds the created contract's creation code with its metadata: after the runtime code
    // when the constructor creates it, inside the runtime code when a function does.
    #[test]
    fn find_by_creation_code_prefix_unlinked_skips_metadata_of_embedded_contracts() {
        let inner_runtime = |hash| runtime_with_metadata(&[0x60, 0x01], hash);
        let inner = |hash| -> Bytes { [&[0x60, 0x02][..], &inner_runtime(hash)].concat().into() };
        let in_ctor_runtime = |hash| runtime_with_metadata(&[0x60, 0x03], hash);
        let in_ctor = |hash, inner_hash| -> Bytes {
            [&[0x60, 0x04][..], &in_ctor_runtime(hash), &inner(inner_hash)].concat().into()
        };
        let in_fn_runtime = |hash, inner_hash| {
            runtime_with_metadata(&[&[0x60, 0x05][..], &inner(inner_hash)].concat(), hash)
        };
        let in_fn = |hash, inner_hash| -> Bytes {
            [&[0x60, 0x06][..], &in_fn_runtime(hash, inner_hash)].concat().into()
        };
        let in_ctor_artifact = contract_artifact("InCtor", in_ctor(1, 1), in_ctor_runtime(1));
        // An incremental build keeps the artifact of the unchanged `Inner` from an earlier build.
        let (mut inner_id, inner_artifact) = contract_artifact("Inner", inner(1), inner_runtime(1));
        inner_id.build_id = "earlier".to_owned();
        let contracts = ContractsByArtifact::new([
            (inner_id.clone(), inner_artifact.clone()),
            in_ctor_artifact.clone(),
            contract_artifact("InFn", in_fn(1, 1), in_fn_runtime(1, 1)),
        ]);

        // Editing `Inner` changes its hash and those of its creators.
        let found = contracts.find_by_creation_code_prefix_unlinked(&in_ctor(2, 2)).unwrap();
        assert_eq!(found.0.name, "InCtor");
        let found = contracts.find_by_creation_code_prefix_unlinked(&in_fn(2, 2)).unwrap();
        assert_eq!(found.0.name, "InFn");

        // Without the `Inner` artifact, nothing shows where its metadata is.
        let contracts = ContractsByArtifact::new([in_ctor_artifact.clone()]);
        assert!(contracts.find_by_creation_code_prefix_unlinked(&in_ctor(2, 2)).is_none());

        // `Inner` compiled under another profile can't be the embedded code.
        inner_id.profile = "other".to_owned();
        let contracts = ContractsByArtifact::new([(inner_id, inner_artifact), in_ctor_artifact]);
        assert!(contracts.find_by_creation_code_prefix_unlinked(&in_ctor(2, 2)).is_none());
    }

    // The runtime code of an embedded creation code is inside it, so its metadata is found once.
    #[test]
    fn embedded_metadata_finds_each_range_once() {
        let inner_runtime = |hash| runtime_with_metadata(&[0x60, 0x01], hash);
        let inner = |hash| -> Bytes { [&[0x60, 0x02][..], &inner_runtime(hash)].concat().into() };
        let outer_runtime = runtime_with_metadata(&[0x60, 0x03], 1);
        let outer: Bytes = [&[0x60, 0x04][..], &outer_runtime, &inner(1)].concat().into();
        let contracts = ContractsByArtifact::new([
            contract_artifact("Inner", inner(1), inner_runtime(1)),
            contract_artifact("Outer", outer.clone(), outer_runtime),
        ]);
        let (outer_id, _) = contracts.iter().find(|(id, _)| id.name == "Outer").unwrap();

        // `Inner`'s metadata at 48 + 4, then `Outer`'s own at 2 + 2.
        assert_eq!(
            contracts.embedded_metadata(outer_id, &outer),
            vec![Offsets { start: 52, length: 42 }, Offsets { start: 4, length: 42 }]
        );
    }

    // `type(Inner).runtimeCode` embeds the runtime code of `Inner` with its metadata hash.
    #[test]
    fn find_by_creation_code_prefix_unlinked_skips_metadata_of_embedded_runtime_code() {
        let inner_runtime = |hash| runtime_with_metadata(&[0x60, 0x01], hash);
        let inner = |hash| -> Bytes { [&[0x60, 0x02][..], &inner_runtime(hash)].concat().into() };
        let outer_runtime = |hash| runtime_with_metadata(&[0x60, 0x03], hash);
        let outer = |hash, inner_hash| -> Bytes {
            [&[0x60, 0x04][..], &outer_runtime(hash), &inner_runtime(inner_hash)].concat().into()
        };
        let contracts = ContractsByArtifact::new([
            contract_artifact("Inner", inner(1), inner_runtime(1)),
            contract_artifact("Outer", outer(1, 1), outer_runtime(1)),
        ]);

        let found = contracts.find_by_creation_code_prefix_unlinked(&outer(2, 2)).unwrap();
        assert_eq!(found.0.name, "Outer");

        // A constructor that returns `Inner`'s runtime code drops its own.
        let returns_inner = |inner_hash| -> Bytes {
            [&[0x60, 0x05][..], &inner_runtime(inner_hash)].concat().into()
        };
        let creator_runtime = |hash| runtime_with_metadata(&[0x60, 0x06], hash);
        let creator = |hash, inner_hash| -> Bytes {
            [&[0x60, 0x07][..], &creator_runtime(hash), &returns_inner(inner_hash)].concat().into()
        };
        let contracts = ContractsByArtifact::new([
            contract_artifact("Inner", inner(1), inner_runtime(1)),
            contract_artifact("Returns", returns_inner(1), outer_runtime(1)),
            contract_artifact("Creator", creator(1, 1), creator_runtime(1)),
        ]);
        let found = contracts.find_by_creation_code_prefix_unlinked(&returns_inner(2)).unwrap();
        assert_eq!(found.0.name, "Returns");
        // `Creator` embeds `Returns`, whose metadata is only `Inner`'s.
        let found = contracts.find_by_creation_code_prefix_unlinked(&creator(2, 2)).unwrap();
        assert_eq!(found.0.name, "Creator");
    }

    // A `PUSH32` constant can hold bytes that look like an IPFS hash entry. They are code, so
    // constants that differ there are different contracts.
    #[test]
    fn find_by_creation_code_prefix_unlinked_compares_metadata_lookalikes() {
        // `PUSH32` of the constant, then `POP`.
        let push =
            |value| [&[0x7f, 0x64][..], b"ipfs", &[0x58, 0x19], &[value; 25], &[0x50]].concat();
        // Metadata under `bytecode_hash = "none"` holds only the compiler version.
        let runtime = |body: &[u8]| -> Bytes {
            [body, &[0xa1, 0x64], b"solc", &[0x43, 0x00, 0x08, 0x26, 0x00, 0x0a]].concat().into()
        };

        // The constant is in the constructor.
        let creation = |value| -> Bytes { [&push(value)[..], &runtime(&[0x00])].concat().into() };
        let contracts =
            ContractsByArtifact::new([contract_artifact("A", creation(0x11), runtime(&[0x00]))]);
        assert!(contracts.find_by_creation_code_prefix_unlinked(&creation(0x22)).is_none());

        // The constant is in a function.
        let creation =
            |value| -> Bytes { [&[0x60, 0x01][..], &runtime(&push(value))].concat().into() };
        let contracts = ContractsByArtifact::new([contract_artifact(
            "A",
            creation(0x11),
            runtime(&push(0x11)),
        )]);
        assert!(contracts.find_by_creation_code_prefix_unlinked(&creation(0x22)).is_none());

        // Code without metadata, under `cbor_metadata = false`, ends with `ISZERO PUSH1 <value> POP
        // STOP DIV`. Its last two bytes read as a length of 4, and `ISZERO` decodes as the CBOR
        // integer 21, which is not metadata.
        let runtime = |value| Bytes::from(vec![0x15, 0x60, value, 0x50, 0x00, 0x04]);
        let creation = |value| -> Bytes { [&[0x60, 0x01][..], &runtime(value)].concat().into() };
        let contracts =
            ContractsByArtifact::new([contract_artifact("A", creation(0x11), runtime(0x11))]);
        assert!(contracts.find_by_creation_code_prefix_unlinked(&creation(0x22)).is_none());
    }

    // Contracts with the same body share their creation code under `bytecode_hash = "none"`.
    #[test]
    fn find_by_creation_code_prefix_unlinked_rejects_ties_and_prefers_longest() {
        let artifact = |name, code| {
            creation_artifact(name, BytecodeObject::Bytecode(code), Default::default())
        };
        let short = Bytes::from_static(&[0x60, 0x01]);
        let long = Bytes::from_static(&[0x60, 0x01, 0x60, 0x02]);

        // `A` would take `0x6002` as constructor arguments.
        let contracts =
            ContractsByArtifact::new([artifact("A", short), artifact("B", long.clone())]);
        assert_eq!(contracts.find_by_creation_code_prefix_unlinked(&long).unwrap().0.name, "B");

        let contracts =
            ContractsByArtifact::new([artifact("A", long.clone()), artifact("B", long.clone())]);
        assert!(contracts.find_by_creation_code_prefix_unlinked(&long).is_none());
    }

    // A file compiled under two profiles can give identical artifacts, which are one contract.
    #[test]
    fn same_contract_in_several_profiles_is_one_match() {
        let code = Bytes::from_static(&[0x60, 0x00, 0xf6, 0x00, 0x01]);
        let (id, mut artifact) =
            creation_artifact("A", BytecodeObject::Bytecode(code.clone()), Default::default());
        artifact.deployed_bytecode = deployed_artifact("A", code.clone()).1.deployed_bytecode;
        // The artifact name carries the profile, as in `out/A.sol/A.cancun.json`.
        let other_profile = ArtifactId {
            path: "out/A.cancun.json".into(),
            name: "A.cancun".to_owned(),
            profile: "cancun".to_owned(),
            ..id.clone()
        };
        let contracts =
            ContractsByArtifact::new([(id, artifact.clone()), (other_profile, artifact)]);

        // Either artifact is fine, since both describe `src/A.sol:A`.
        assert!(contracts.find_by_creation_code_prefix_unlinked(&code).is_some());
        assert!(contracts.find_by_deployed_code_exact_unique(&code).is_some());
        assert!(contracts.find_by_deployed_code_exact_unambiguous(&code).unwrap().is_some());
        // Only the metadata differs.
        let edited = Bytes::from_static(&[0x60, 0x00, 0xa0, 0x00, 0x01]);
        assert!(contracts.find_by_deployed_code_exact_unambiguous(&edited).unwrap().is_some());
    }

    // Before solc 0.5, placeholders hold the library name instead of its hash.
    #[test]
    fn find_by_deployed_code_exact_ignores_pre_0_5_link_placeholders() {
        let (id, mut artifact) = deployed_artifact("A", Bytes::new());
        artifact.deployed_bytecode = Some(CompactDeployedBytecode {
            bytecode: Some(CompactBytecode {
                object: BytecodeObject::Unlinked(format!("600073{:_<38}__6001", "__src/A.sol:Lib")),
                source_map: None,
                link_references: BTreeMap::from([(
                    "src/A.sol".to_string(),
                    BTreeMap::from([("Lib".to_string(), vec![Offsets { start: 3, length: 20 }])]),
                )]),
                coverage_aliases: Vec::new(),
                ethdebug: None,
            }),
            immutable_references: Default::default(),
        });
        let contracts = ContractsByArtifact::new([(id, artifact)]);

        let linked = [&[0x60, 0x00, 0x73][..], &[0xab; 20], &[0x60, 0x01]].concat();
        assert_eq!(contracts.find_by_deployed_code_exact(&linked).unwrap().0.name, "A");
    }
}
