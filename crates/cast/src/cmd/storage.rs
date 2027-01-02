use crate::opts::parse_slot;
use alloy_chains::Chain;
use alloy_ens::NameOrAddress;
use alloy_network::{AnyNetwork, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, U256, b256, hex, keccak256};
use alloy_provider::Provider;
use alloy_rpc_types::{BlockId, TransactionRequest};
use clap::Parser;
use evmole::{ContractInfoArgs, ProxySource, ProxyValue, StorageRecord, StorageRef};
use eyre::{Context, Result};
use foundry_block_explorers::contract::Metadata as ContractMetadata;
use foundry_cli::{
    opts::{BuildOpts, EtherscanOpts, RpcOpts},
    utils,
    utils::LoadConfig,
};
use foundry_common::{
    abi::find_source,
    compile::{ProjectCompiler, add_storage_layout_output, etherscan_project},
    constants::EIP1967_IMPLEMENTATION_SLOT,
    has_metadata_hash, shell,
};
use foundry_compilers::{
    Artifact, ArtifactId, Project, ProjectCompileOutput,
    artifacts::{ConfigurableContractArtifact, StorageLayout},
    compilers::solc::{Solc, SolcCompiler},
};
use foundry_config::{
    Config,
    figment::{self, Metadata, Profile, value::Dict},
    impl_figment_convert_cast,
};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path, str::FromStr};

/// The minimum Solc version for outputting storage layouts.
///
/// <https://github.com/ethereum/solidity/blob/develop/Changelog.md#065-2020-04-06>
const MIN_SOLC: Version = Version::new(0, 6, 5);

/// `keccak256("PROXIABLE")`, the EIP-1822 implementation slot.
const EIP1822_IMPLEMENTATION_SLOT: B256 =
    b256!("0xc5f16f0fcc639fa48a6947836d9850f504798523bf8c9a3a87d5876cf622bcf7");

/// `keccak256("org.zeppelinos.proxy.implementation")`, OpenZeppelin's pre-EIP-1967 slot.
const OPENZEPPELIN_IMPLEMENTATION_SLOT: B256 =
    b256!("0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3");

/// `implementation()`, the selector a beacon answers with its implementation address.
const BEACON_IMPLEMENTATION_SELECTOR: [u8; 4] = [0x5c, 0x60, 0xda, 0x1b];

/// The maximum number of proxies followed when inferring a storage layout.
const MAX_PROXY_HOPS: usize = 3;

/// CLI arguments for `cast storage`.
#[derive(Clone, Debug, Parser)]
pub struct StorageArgs {
    /// The contract address.
    #[arg(value_parser = NameOrAddress::from_str)]
    address: NameOrAddress,

    /// The storage slot number. If not provided, it gets the full storage layout.
    #[arg(value_parser = parse_slot)]
    base_slot: Option<B256>,

    /// The storage offset from the base slot. If not provided, it is assumed to be zero.
    #[arg(value_parser = utils::parse_uint::<U256>, default_value_t = U256::ZERO)]
    offset: U256,

    /// The known proxy address. If provided, the storage layout is retrieved from this address.
    #[arg(long,value_parser = NameOrAddress::from_str)]
    proxy: Option<NameOrAddress>,

    /// Fall back to a storage layout inferred from the deployed bytecode when no verified source
    /// is available.
    ///
    /// Inferred layouts have no variable names: each row shows the slot, byte offset, width and
    /// kind (scalar, map, dyn_array or bytes). Proxies are followed to their implementation, and
    /// values are always read from the given address.
    #[arg(long)]
    infer_layout: bool,

    /// The block height to query at.
    ///
    /// Can also be the tags earliest, finalized, safe, latest, or pending.
    #[arg(long, short = 'B', short_alias = 'b')]
    block: Option<BlockId>,

    #[command(flatten)]
    rpc: RpcOpts,

    #[command(flatten)]
    etherscan: EtherscanOpts,

    #[command(flatten)]
    build: BuildOpts,

    /// Specify the solc version to compile with. Overrides detected version.
    #[arg(long, value_parser = Version::parse)]
    solc_version: Option<Version>,
}

impl_figment_convert_cast!(StorageArgs);

impl figment::Provider for StorageArgs {
    fn metadata(&self) -> Metadata {
        Metadata::named("StorageArgs")
    }

    fn data(&self) -> Result<figment::value::Map<Profile, Dict>, figment::Error> {
        let mut map = self.build.data()?;
        let dict = map.get_mut(&Config::selected_profile()).unwrap();
        dict.extend(self.rpc.dict());
        dict.extend(self.etherscan.dict());
        Ok(map)
    }
}

impl StorageArgs {
    pub async fn run(self) -> Result<()> {
        let config = self.load_config()?;

        let Self { address, base_slot, offset, block, build, .. } = self;
        let provider = utils::get_provider(&config)?;
        let address = address.resolve(&provider).await?;

        // Slot was provided, perform a simple RPC call
        if let Some(slot) = base_slot {
            let slot = Into::<U256>::into(slot).saturating_add(offset);
            sh_println!(
                "{}",
                B256::from(
                    provider
                        .get_storage_at(address, slot)
                        .block_id(block.unwrap_or_default())
                        .await?
                )
            )?;
            return Ok(());
        }

        // No slot was provided: get deployed bytecode at given address
        let address_code =
            provider.get_code_at(address).block_id(block.unwrap_or_default()).await?;
        if address_code.is_empty() {
            eyre::bail!("Provided address has no deployed code and thus no storage");
        }

        // The layout comes from `--proxy` when provided, the values always from `address`.
        let source_address = match self.proxy {
            Some(proxy) => proxy.resolve(&provider).await?,
            None => address,
        };
        let source_code = if source_address == address {
            address_code
        } else {
            provider.get_code_at(source_address).block_id(block.unwrap_or_default()).await?
        };
        if source_code.is_empty() {
            eyre::bail!("Provided proxy address has no deployed code and thus no storage layout");
        }

        // Check if we're in a forge project and if we can find the source's code.
        let project = build.project()?;
        if project.paths.has_input_files()
            && let Some(artifact) = compile_local_storage_layout(
                &project,
                &source_code,
                shell::is_json(),
                config.dynamic_test_linking,
            )?
        {
            if has_storage_layout(&artifact) || !self.infer_layout {
                return fetch_and_print_storage(provider, address, block, &artifact).await;
            }
            sh_warn!(
                "Local storage layout is empty; falling back to verified source or inferred layout."
            )?;
        }

        let chain = utils::get_chain(config.chain, &provider).await?;
        let client = match config.get_etherscan_config_with_chain(Some(chain))? {
            Some(etherscan_config) => explorer_client(
                etherscan_config.into_client_with_no_proxy(config.eth_rpc_no_proxy),
                self.infer_layout,
            )?,
            None => match self.etherscan.key() {
                Some(api_key) => explorer_client(
                    foundry_block_explorers::Client::new(chain, api_key),
                    self.infer_layout,
                )?,
                None if self.infer_layout => None,
                None => {
                    eyre::bail!(
                        "You must provide an Etherscan API key if you're fetching a remote contract's storage."
                    )
                }
            },
        };

        if let Some(client) = client {
            match fetch_etherscan_storage_layout(client, source_address, chain, self.solc_version)
                .await
            {
                Ok(artifact) => {
                    if has_storage_layout(&artifact) || !self.infer_layout {
                        return fetch_and_print_storage(provider, address, block, &artifact).await;
                    }
                    sh_warn!(
                        "Verified storage layout is empty; falling back to a layout inferred from bytecode."
                    )?;
                }
                Err(err) if self.infer_layout => {
                    sh_warn!("Could not fetch verified source: {err:#}")?;
                }
                Err(err) => return Err(err),
            }
        }

        let layout_code =
            resolve_layout_source(&provider, address, source_address, source_code, block).await?;
        sh_warn!("Storage layout inferred from bytecode; variable names are unavailable.")?;
        fetch_and_print_inferred_storage(provider, address, block, &layout_code).await
    }
}

/// Returns whether the artifact contains a non-empty storage layout.
fn has_storage_layout(artifact: &ConfigurableContractArtifact) -> bool {
    artifact.storage_layout.as_ref().is_some_and(|layout| !layout.storage.is_empty())
}

/// Returns the explorer client, or `None` when initialization fails and layout inference can
/// fall back to the bytecode.
fn explorer_client(
    result: std::result::Result<
        foundry_block_explorers::Client,
        foundry_block_explorers::errors::EtherscanError,
    >,
    infer_layout: bool,
) -> Result<Option<foundry_block_explorers::Client>> {
    match result {
        Ok(client) => Ok(Some(client)),
        Err(err) if infer_layout => {
            sh_warn!("Could not initialize explorer client: {err:#}")?;
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

/// Fetches and compiles the verified source for `source_address` from Etherscan.
async fn fetch_etherscan_storage_layout(
    client: foundry_block_explorers::Client,
    source_address: Address,
    chain: Chain,
    solc_version: Option<Version>,
) -> Result<ConfigurableContractArtifact> {
    // Etherscan may report `source_address` as a proxy itself, in which case the sources come
    // from its current implementation.
    let (source_address, source) = find_source(client, source_address).await?;
    let metadata = source.items.first().unwrap();
    if metadata.is_vyper() {
        eyre::bail!("Contract at provided address is not a valid Solidity contract");
    }

    compile_etherscan_storage_layout(
        metadata,
        source_address,
        Config::foundry_etherscan_chain_cache_dir(chain).as_deref(),
        solc_version,
    )
}

/// Compiles the verified sources fetched from `source_address` and returns the contract's
/// artifact.
///
/// The sources are cached under `chain_cache_dir`, or in a temporary directory without one.
fn compile_etherscan_storage_layout(
    metadata: &ContractMetadata,
    source_address: Address,
    chain_cache_dir: Option<&Path>,
    solc_version: Option<Version>,
) -> Result<ConfigurableContractArtifact> {
    // Create or reuse a persistent cache for Etherscan sources; fall back to a temp dir.
    // Key it by the address the sources were fetched from, so that proxies with different or
    // upgraded implementations never write their trees into the same directory. Older versions
    // keyed `sources/` by the proxy address, so those entries can hold another contract's files.
    let mut root_path = chain_cache_dir
        .map(|cache_dir| cache_dir.join("storage_sources").join(source_address.to_string()));
    if let Some(path) = &root_path
        && let Err(err) = std::fs::create_dir_all(path)
    {
        sh_warn!("Could not create etherscan cache dir, falling back to temp: {err}")?;
        root_path = None;
    }
    let _temp_dir;
    let root_path = match root_path {
        Some(path) => path,
        None => {
            _temp_dir = tempfile::tempdir()?;
            _temp_dir.path().to_path_buf()
        }
    };
    let mut project = etherscan_project(metadata, &root_path)?;
    add_storage_layout_output(&mut project);

    // Decide on compiler to use (user override -> metadata -> autodetect).
    let meta_version = metadata.compiler_version()?;
    let auto_detect = solc_version.is_none() && meta_version < MIN_SOLC;
    project.compiler.solc = Some(match solc_version {
        Some(user_version) => {
            if user_version < MIN_SOLC {
                sh_warn!(
                    "The provided --solc-version is {user_version} while the minimum version for \
                     storage layouts is {MIN_SOLC} and as a result the output may be empty."
                )?;
            }
            SolcCompiler::Specific(Solc::find_or_install(&user_version)?)
        }
        None if auto_detect => SolcCompiler::AutoDetect,
        None => SolcCompiler::Specific(Solc::find_or_install(&meta_version)?),
    });

    let find_artifact = |out: &ProjectCompileOutput| {
        out.artifacts()
            .find(|(name, _)| name == &metadata.contract_name)
            .map(|(_, artifact)| artifact.clone())
            .ok_or_else(|| eyre::eyre!("Could not find artifact"))
    };
    let out = ProjectCompiler::new().quiet(true).compile(&project)?;
    let mut artifact = find_artifact(&out)?;
    if auto_detect && artifact.storage_layout.as_ref().is_none_or(|l| l.storage.is_empty()) {
        // Try recompiling with the minimum version.
        sh_warn!(
            "The requested contract was compiled with {meta_version} while the minimum version \
             for storage layouts is {MIN_SOLC} and as a result the output may be empty.",
        )?;
        project.compiler.solc = Some(SolcCompiler::Specific(Solc::find_or_install(&MIN_SOLC)?));
        if let Ok(out) = ProjectCompiler::new().quiet(true).compile(&project) {
            artifact = find_artifact(&out)?;
        }
    }

    Ok(artifact)
}

/// Finds the local artifact matching `address_code` and produces its storage layout.
///
/// Human-readable output compiles only the target's source and imports when safe. JSON and unsafe
/// cases retain the full-project compile to preserve existing behavior.
fn compile_local_storage_layout(
    project: &Project,
    address_code: &Bytes,
    json: bool,
    dynamic_test_linking: bool,
) -> Result<Option<ConfigurableContractArtifact>> {
    // The JSON output exposes compiler-assigned AST IDs, which change when the compilation unit is
    // reduced to the target's dependency graph. Preserve those IDs by retaining the full compile.
    let full_compile = json
        || project.build_info
        || !project.cache_path().is_file()
        || !project.paths.artifacts.is_dir();
    if !full_compile {
        // Match the build's dynamic test linking so the build cache stays valid.
        let output = ProjectCompiler::new()
            .quiet(false)
            .dynamic_test_linking(dynamic_test_linking)
            .compile(project)?;
        let Some((target, artifact)) = find_unique_artifact(project, output, address_code)? else {
            return Ok(None);
        };
        if artifact.storage_layout.is_some() {
            return Ok(Some(artifact));
        }
        if let Ok(output) = compile_target_storage_layout(project, &target)
            && let Some(artifact) = find_target_artifact(output, &target, address_code)
        {
            return Ok(Some(artifact));
        }
    }

    // JSON keeps the native compile for its AST IDs; otherwise match the build cache.
    let output = compile_full_storage_layout(project, json, !json && dynamic_test_linking)?;
    Ok(find_unique_artifact(project, output, address_code)?.map(|(_, artifact)| artifact))
}

/// Returns whether `code` is the artifact's deployed bytecode.
///
/// Immutables are zero in the artifact and only filled in at deployment, so their values are
/// ignored, but only when the artifact ends in a metadata hash. The hash commits to the sources,
/// so the rest of the code still has to come from the same contract.
fn has_deployed_code(artifact: &ConfigurableContractArtifact, code: &Bytes) -> bool {
    let Some(deployed_code) = artifact.get_deployed_bytecode_bytes() else { return false };
    if deployed_code[..] == code[..] {
        return true;
    }
    if deployed_code.len() != code.len() || !has_metadata_hash(&deployed_code) {
        return false;
    }

    let mut code = code.to_vec();
    let immutables =
        artifact.deployed_bytecode.iter().flat_map(|b| b.immutable_references.values());
    for offsets in immutables.flatten() {
        let range = offsets.start as usize..offsets.start as usize + offsets.length as usize;
        let (Some(value), Some(placeholder)) =
            (code.get_mut(range.clone()), deployed_code.get(range))
        else {
            return false;
        };
        value.copy_from_slice(placeholder);
    }
    deployed_code[..] == code[..]
}

fn find_target_artifact(
    output: ProjectCompileOutput,
    target: &ArtifactId,
    address_code: &Bytes,
) -> Option<ConfigurableContractArtifact> {
    output.into_artifacts().find_map(|(id, artifact)| {
        (same_artifact(&id, target)
            && artifact.storage_layout.is_some()
            && has_deployed_code(&artifact, address_code))
        .then_some(artifact)
    })
}

/// Returns the artifact whose deployed bytecode is `code`.
///
/// Fails if the code matches more than one contract, since each can have a different storage
/// layout.
fn find_unique_artifact(
    project: &Project,
    output: ProjectCompileOutput,
    code: &Bytes,
) -> Result<Option<(ArtifactId, ConfigurableContractArtifact)>> {
    let mut found = None;
    let mut contracts = BTreeSet::new();
    for (id, artifact) in output.into_artifacts() {
        if has_deployed_code(&artifact, code) {
            contracts.insert(id.clone().with_stripped_file_prefixes(project.root()).identifier());
            found.get_or_insert((id, artifact));
        }
    }
    if contracts.len() > 1 {
        let contracts = contracts.into_iter().collect::<Vec<_>>().join(", ");
        eyre::bail!("Deployed code matches multiple local contracts: {contracts}");
    }
    Ok(found)
}

fn compile_target_storage_layout(
    project: &Project,
    target: &ArtifactId,
) -> Result<ProjectCompileOutput> {
    let mut project = project.clone();
    project.no_artifacts = true;
    add_storage_layout_output(&mut project);
    ProjectCompiler::new().quiet(true).files([target.source.clone()]).compile(&project)
}

fn compile_full_storage_layout(
    project: &Project,
    quiet: bool,
    dynamic_test_linking: bool,
) -> Result<ProjectCompileOutput> {
    let mut project = project.clone();
    add_storage_layout_output(&mut project);
    ProjectCompiler::new().quiet(quiet).dynamic_test_linking(dynamic_test_linking).compile(&project)
}

/// Returns whether two artifact IDs identify the same contract across compiler runs.
///
/// Changing the output selection changes the build ID, and compiling fewer files can change an
/// artifact path that was disambiguated due to a name collision. Neither can be used to match the
/// normal compile against the targeted storage-layout compile.
fn same_artifact(left: &ArtifactId, right: &ArtifactId) -> bool {
    left.name == right.name
        && left.source == right.source
        && left.version == right.version
        && left.profile == right.profile
}

/// Returns the value of a storage slot as returned by `eth_getStorageAt`, applying the offset if
/// necessary.
fn slot_value(raw_slot_value: B256, offset: i64, number_of_bytes: Option<usize>) -> B256 {
    let offset = offset as usize;
    let end = number_of_bytes.map_or(32, |n| (offset + n).min(32));
    // Reverse range, because the value is stored in big endian.
    B256::left_padding_from(&raw_slot_value[32 - end..32 - offset])
}

/// Represents the storage layout of a contract and its values.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StorageReport {
    #[serde(flatten)]
    layout: StorageLayout,
    values: Vec<B256>,
}

async fn fetch_and_print_storage<P: Provider<AnyNetwork>>(
    provider: P,
    address: Address,
    block: Option<BlockId>,
    artifact: &ConfigurableContractArtifact,
) -> Result<()> {
    let Some(layout) = artifact.storage_layout.as_ref().filter(|l| !l.storage.is_empty()) else {
        sh_warn!("Storage layout is empty.")?;
        return Ok(());
    };
    let values = futures::future::try_join_all(layout.storage.iter().map(|storage_slot| async {
        let slot = B256::from(U256::from_str(&storage_slot.slot)?);
        let raw_slot_value = provider
            .get_storage_at(address, slot.into())
            .block_id(block.unwrap_or_default())
            .await?;
        let storage_type = layout.types.get(&storage_slot.storage_type);
        let value = slot_value(
            raw_slot_value.into(),
            storage_slot.offset,
            storage_type.and_then(|t| t.number_of_bytes.parse::<usize>().ok()),
        );
        Ok::<_, eyre::Report>(value)
    }))
    .await?;

    if shell::is_json() {
        let report = StorageReport { layout: layout.clone(), values };
        sh_println!("{}", serde_json::to_string_pretty(&report)?)?;
        return Ok(());
    }

    let mut table = shell::table();
    table.set_header(["Name", "Type", "Slot", "Offset", "Bytes", "Value", "Hex Value", "Contract"]);
    for (slot, value) in layout.storage.iter().zip(values) {
        let storage_type = layout.types.get(&slot.storage_type);
        table.add_row([
            slot.label.as_str(),
            storage_type.map_or("?", |t| &t.label),
            &slot.slot,
            &slot.offset.to_string(),
            storage_type.map_or("?", |t| &t.number_of_bytes),
            &Into::<U256>::into(value).to_string(),
            &value.to_string(),
            &slot.contract,
        ]);
    }
    sh_println!("\n{table}\n")?;
    Ok(())
}

/// The kind of a storage variable inferred from bytecode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InferredKind {
    /// A value type packed into one slot (integers, addresses, booleans, fixed bytes).
    Scalar,
    /// A mapping, reported at its base slot.
    Map,
    /// A dynamic array, reported at its length slot.
    DynArray,
    /// `bytes` or `string`.
    Bytes,
}

impl InferredKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Scalar => "scalar",
            Self::Map => "map",
            Self::DynArray => "dyn_array",
            Self::Bytes => "bytes",
        }
    }
}

/// A storage variable inferred from bytecode, with its value read from the target address.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct InferredStorageSlot {
    /// The 32-byte slot, as 0x-prefixed hex.
    slot: String,
    /// Byte offset within the slot, counted from the least significant byte.
    offset: u8,
    /// Width in bytes.
    width: u8,
    /// What the variable holds.
    kind: InferredKind,
    /// The value read from the slot, with the variable's bytes extracted.
    value: B256,
}

/// The inferred storage layout report printed with `--json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct InferredStorageReport {
    inferred: bool,
    storage: Vec<InferredStorageSlot>,
}

/// Returns the kind and width in bytes of an evmole storage record.
fn inferred_kind_and_width(record: &StorageRecord) -> (InferredKind, u8) {
    let raw_type = record.r#type.trim();
    if raw_type.starts_with("mapping(") {
        return (InferredKind::Map, 32);
    }
    if raw_type.ends_with("[]") {
        return (InferredKind::DynArray, 32);
    }
    if raw_type == "bytes" || raw_type == "string" {
        return (InferredKind::Bytes, 32);
    }
    if raw_type == "bool" {
        return (InferredKind::Scalar, 1);
    }
    if raw_type == "address" {
        return (InferredKind::Scalar, 20);
    }
    if let Some(n) = raw_type.strip_prefix("bytes").and_then(|rest| rest.parse::<u8>().ok())
        && (1..=32).contains(&n)
    {
        return (InferredKind::Scalar, n);
    }
    if let Some(rest) = raw_type.strip_prefix("uint").or_else(|| raw_type.strip_prefix("int")) {
        if rest.is_empty() {
            return (InferredKind::Scalar, 32);
        }
        if let Ok(bits) = rest.parse::<u16>()
            && (8..=256).contains(&bits)
            && bits % 8 == 0
        {
            return (InferredKind::Scalar, (bits / 8) as u8);
        }
    }
    (InferredKind::Scalar, 32)
}

/// Filters out dynamic array element slots from evmole's storage records.
///
/// evmole reports `keccak256(slot) + index` as a plain slot when a function pushes to a dynamic
/// array whose length is unknown during symbolic execution. Declared variables at hashed slots,
/// such as ERC-7201 namespaces or unstructured storage, are not derived from another record's
/// slot and are kept.
fn filter_inferred_records(records: Vec<StorageRecord>) -> Vec<StorageRecord> {
    const MAX_ARRAY_INDEX: u64 = 1024;
    let base_slots = records.iter().map(|record| record.slot).collect::<Vec<_>>();
    records
        .into_iter()
        .filter(|record| {
            let slot = U256::from_be_bytes(record.slot);
            !base_slots.iter().any(|base| {
                let hash = U256::from_be_bytes(keccak256(base).0);
                slot.checked_sub(hash).is_some_and(|index| index <= U256::from(MAX_ARRAY_INDEX))
            })
        })
        .collect()
}

/// Formats a 32-byte slot as minimal 0x-prefixed hex, dropping leading zeros.
fn short_slot(slot: &str) -> String {
    let hex = slot.trim_start_matches("0x").trim_start_matches('0');
    if hex.is_empty() { "0x0".to_string() } else { format!("0x{hex}") }
}

async fn fetch_and_print_inferred_storage<P: Provider<AnyNetwork>>(
    provider: P,
    address: Address,
    block: Option<BlockId>,
    code: &Bytes,
) -> Result<()> {
    let storage = std::panic::catch_unwind(|| {
        evmole::contract_info(ContractInfoArgs::new(code).with_storage()).storage
    })
    .map_err(|_| eyre::eyre!("Failed to infer a storage layout from the bytecode"))?
    .unwrap_or_default();
    let records = filter_inferred_records(storage);
    if records.is_empty() {
        sh_warn!("No storage variables found in the bytecode.")?;
        if shell::is_json() {
            let report = InferredStorageReport { inferred: true, storage: Vec::new() };
            sh_println!("{}", serde_json::to_string_pretty(&serde_json::to_value(report)?)?)?;
        }
        return Ok(());
    }

    let entries = records
        .into_iter()
        .map(|record| {
            let (kind, width) = inferred_kind_and_width(&record);
            let (offset, width) = if kind == InferredKind::Scalar {
                let offset = record.offset.min(31);
                (offset, width.min(32 - offset).max(1))
            } else {
                (0, 32)
            };
            (B256::from(record.slot), offset, width, kind)
        })
        .collect::<Vec<_>>();

    let values =
        futures::future::try_join_all(entries.iter().map(|(slot, offset, width, _)| async {
            let raw = provider
                .get_storage_at(address, (*slot).into())
                .block_id(block.unwrap_or_default())
                .await?;
            Ok::<_, eyre::Report>(slot_value(
                raw.into(),
                i64::from(*offset),
                Some(usize::from(*width)),
            ))
        }))
        .await?;

    let slots = entries
        .into_iter()
        .zip(values)
        .map(|((slot, offset, width, kind), value)| InferredStorageSlot {
            slot: slot.to_string(),
            offset,
            width,
            kind,
            value,
        })
        .collect::<Vec<_>>();

    if shell::is_json() {
        let report = InferredStorageReport { inferred: true, storage: slots };
        sh_println!("{}", serde_json::to_string_pretty(&serde_json::to_value(report)?)?)?;
        return Ok(());
    }

    let mut table = shell::table();
    table.set_header(["Slot", "Offset", "Width", "Kind", "Value", "Hex Value"]);
    for slot in &slots {
        let slot_text = short_slot(&slot.slot);
        let offset = slot.offset.to_string();
        let width = slot.width.to_string();
        let value = Into::<U256>::into(slot.value).to_string();
        let hex_value = slot.value.to_string();
        table.add_row([
            slot_text.as_str(),
            offset.as_str(),
            width.as_str(),
            slot.kind.as_str(),
            value.as_str(),
            hex_value.as_str(),
        ]);
    }
    sh_println!("\n{table}\n")?;
    Ok(())
}

/// The kind of proxy detected in bytecode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProxyKind {
    Minimal,
    Eip1967,
    Eip1822,
    OpenZeppelin,
    Beacon,
    Eip7702,
    Diamond,
    Delegatecall,
}

impl ProxyKind {
    const fn description(self) -> &'static str {
        match self {
            Self::Minimal => "an EIP-1167 minimal proxy",
            Self::Eip1967 => "an EIP-1967 proxy",
            Self::Eip1822 => "an EIP-1822 proxy",
            Self::OpenZeppelin => "an OpenZeppelin (pre-EIP-1967) proxy",
            Self::Beacon => "an EIP-1967 beacon proxy",
            Self::Eip7702 => "an EIP-7702 delegation",
            Self::Diamond => "a diamond-style proxy",
            Self::Delegatecall => "a delegatecall proxy",
        }
    }
}

/// Returns the implementation address of an EIP-1167 minimal proxy, if `code` is one.
fn minimal_proxy_implementation(code: &[u8]) -> Option<&[u8]> {
    const CLASSIC: ([u8; 9], [u8; 9], [u8; 4]) =
        (hex!("363d3d373d3d3d363d"), hex!("5af43d82803e903d91"), hex!("57fd5bf3"));
    const PUSH0: ([u8; 8], [u8; 7], [u8; 8]) =
        (hex!("365f5f375f5f365f"), hex!("5af43d5f5f3e60"), hex!("573d5ffd5b3d5ff3"));
    fn take_address(rest: &[u8]) -> Option<(&[u8], &[u8])> {
        let (&push, rest) = rest.split_first()?;
        let n = usize::from(push.checked_sub(0x5f)?);
        ((1..=20).contains(&n) && rest.len() >= n).then(|| rest.split_at(n))
    }
    if let Some(rest) = code.strip_prefix(&CLASSIC.0)
        && let Some((address, rest)) = take_address(rest)
        && let Some(rest) = rest.strip_prefix(&CLASSIC.1)
        && let Some((&push, rest)) = rest.split_first()
        && let Some((&jump, rest)) = rest.split_first()
        && push == 0x60
        && rest.starts_with(&CLASSIC.2)
        && usize::from(jump) + (20 - address.len()) == 0x2b
    {
        return Some(address);
    }
    if let Some(rest) = code.strip_prefix(&PUSH0.0)
        && let Some((address, rest)) = take_address(rest)
        && let Some(rest) = rest.strip_prefix(&PUSH0.1)
        && let Some((&jump, rest)) = rest.split_first()
        && rest.starts_with(&PUSH0.2)
        && usize::from(jump) + (20 - address.len()) == 0x29
    {
        return Some(address);
    }
    None
}

fn proxy_kind_for_slot(slot: &[u8; 32]) -> Option<ProxyKind> {
    let slot = B256::from(*slot);
    if slot == EIP1967_IMPLEMENTATION_SLOT {
        Some(ProxyKind::Eip1967)
    } else if slot == EIP1822_IMPLEMENTATION_SLOT {
        Some(ProxyKind::Eip1822)
    } else if slot == OPENZEPPELIN_IMPLEMENTATION_SLOT {
        Some(ProxyKind::OpenZeppelin)
    } else {
        None
    }
}

/// Detects whether `code` forwards its calls to another contract and where the target comes from.
fn detect_proxy(code: &[u8]) -> Option<(ProxyKind, Option<ProxySource>)> {
    let sources = std::panic::catch_unwind(|| {
        evmole::contract_info(ContractInfoArgs::new(code).with_proxy()).proxy
    })
    .ok()
    .flatten()
    .unwrap_or_default();
    if sources.is_empty() {
        return None;
    }
    // Several forwarding sources mean the probe found more than one possible
    // destination (e.g. two literal addresses, or a literal fallback next to a
    // per-selector facet lookup). Following just one would report a partial
    // layout, so treat the proxy as having no single implementation.
    if sources.len() > 1 {
        let kind = if sources.iter().any(|source| matches!(source, ProxySource::PerSelector)) {
            ProxyKind::Diamond
        } else {
            ProxyKind::Delegatecall
        };
        return Some((kind, None));
    }
    let source = &sources[0];
    // A standard implementation slot names the kind outright.
    if let ProxySource::Storage(storage) = source
        && storage.size == 20
        && let Some(kind) = proxy_kind_for_slot(&storage.slot)
    {
        return Some((kind, Some(source.clone())));
    }
    // A beacon: another contract, asked `implementation()` with no arguments.
    if let ProxySource::Call { selector: Some(selector), args, .. } = source
        && *selector == BEACON_IMPLEMENTATION_SELECTOR
        && args.is_empty()
    {
        return Some((ProxyKind::Beacon, Some(source.clone())));
    }
    if matches!(source, ProxySource::Address(_)) {
        let kind = if minimal_proxy_implementation(code).is_some() {
            ProxyKind::Minimal
        } else {
            ProxyKind::Delegatecall
        };
        return Some((kind, Some(source.clone())));
    }
    if matches!(source, ProxySource::Storage(_)) {
        return Some((ProxyKind::Delegatecall, Some(source.clone())));
    }
    if matches!(source, ProxySource::Eip7702(_)) {
        return Some((ProxyKind::Eip7702, Some(source.clone())));
    }
    if matches!(source, ProxySource::PerSelector) {
        return Some((ProxyKind::Diamond, None));
    }
    // A lookup the probe cannot name still forwards.
    Some((ProxyKind::Delegatecall, None))
}

/// Extracts an address from a storage word at the given offset from its low end.
fn address_from_storage_ref(word: B256, storage: &StorageRef) -> Option<Address> {
    let end = 32usize.checked_sub(usize::from(storage.offset))?;
    let start = end.checked_sub(20)?;
    let address = Address::from_slice(&word[start..end]);
    (!address.is_zero()).then_some(address)
}

/// Resolves the implementation address a proxy forwards to, reading chain state when needed.
///
/// `storage_address` is the account whose storage the proxy code runs against: the
/// original address across delegatecall hops, since delegatecall keeps its storage.
async fn resolve_proxy_target<P: Provider<AnyNetwork>>(
    provider: &P,
    storage_address: Address,
    source: &ProxySource,
    block: Option<BlockId>,
) -> Result<Option<Address>> {
    let block_id = block.unwrap_or_default();
    match source {
        ProxySource::Address(address) | ProxySource::Eip7702(address) => {
            Ok(Some(Address::from(*address)))
        }
        ProxySource::Storage(storage) => {
            let word = provider
                .get_storage_at(storage_address, B256::from(storage.slot).into())
                .block_id(block_id)
                .await?;
            Ok(address_from_storage_ref(word.into(), storage))
        }
        ProxySource::Call { address, selector: Some(selector), args }
            if *selector == BEACON_IMPLEMENTATION_SELECTOR && args.is_empty() =>
        {
            let beacon = match address {
                ProxyValue::Constant(address) => Address::from(*address),
                ProxyValue::Storage(storage) => {
                    let word = provider
                        .get_storage_at(storage_address, B256::from(storage.slot).into())
                        .block_id(block_id)
                        .await?;
                    let Some(beacon) = address_from_storage_ref(word.into(), storage) else {
                        return Ok(None);
                    };
                    beacon
                }
            };
            if beacon.is_zero() {
                return Ok(None);
            }
            let tx = TransactionRequest::default()
                .with_to(beacon)
                .with_input(Bytes::copy_from_slice(&BEACON_IMPLEMENTATION_SELECTOR));
            let output =
                provider.call(tx.into()).block(block_id).await.wrap_err_with(|| {
                    format!("failed to call implementation() on beacon {beacon}")
                })?;
            let Some(word) = output.get(..32) else {
                return Ok(None);
            };
            let address = Address::from_slice(&word[12..32]);
            Ok((!address.is_zero()).then_some(address))
        }
        _ => Ok(None),
    }
}

/// Follows proxies starting at `code_address` and returns the code to infer the layout from.
async fn resolve_layout_source<P: Provider<AnyNetwork>>(
    provider: &P,
    storage_address: Address,
    mut code_address: Address,
    mut code: Bytes,
    block: Option<BlockId>,
) -> Result<Bytes> {
    // Delegatecalls keep the storage of the account whose code started the chain, so
    // every hop reads implementation and beacon slots from `storage_address` while
    // the code is fetched from each target in turn.
    for hop in 0..=MAX_PROXY_HOPS {
        let Some((kind, source)) = detect_proxy(&code) else {
            return Ok(code);
        };
        let Some(source) = source else {
            eyre::bail!(
                "Contract at {code_address} looks like {}, but it has no single implementation to \
                 follow; cannot infer its storage layout",
                kind.description()
            );
        };
        if hop == MAX_PROXY_HOPS {
            eyre::bail!(
                "Contract at {code_address} is still {} after following {MAX_PROXY_HOPS} proxies; \
                 cannot infer its storage layout",
                kind.description()
            );
        }
        let Some(target) = resolve_proxy_target(provider, storage_address, &source, block).await?
        else {
            eyre::bail!(
                "Contract at {code_address} looks like {}, but its implementation could not be \
                 resolved; cannot infer its storage layout",
                kind.description()
            );
        };
        sh_status!(
            "Following {} at {code_address} to its implementation {target}",
            kind.description()
        )?;
        let target_code = provider.get_code_at(target).block_id(block.unwrap_or_default()).await?;
        if target_code.is_empty() {
            eyre::bail!(
                "Contract at {code_address} looks like {}, but its implementation {target} has no \
                 deployed code; cannot infer its storage layout",
                kind.description()
            );
        }
        code_address = target;
        code = target_code;
    }
    unreachable!("the loop returns or bails on the last hop")
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_block_explorers::contract::SourceCodeMetadata;
    use foundry_compilers::{PathStyle, artifacts::BytecodeHash};
    use foundry_config::{CompilationRestrictions, SettingsOverrides, filter::GlobMatcher};
    use foundry_test_utils::{
        TestProject,
        util::{OTHER_SOLC_VERSION, SOLC_VERSION},
    };

    fn load_project(project: &TestProject) -> Project {
        load_project_with_config(project, Config::with_root(project.root()))
    }

    fn load_project_with_config(project: &TestProject, config: Config) -> Project {
        let project = config.canonic_at(project.root()).project().unwrap();
        assert!(project.paths.has_input_files(), "{:?}", project.paths);
        project
    }

    /// Compiles `project` and returns the artifact id and deployed code of `name` in `source`.
    fn compile_target(project: &Project, source: &Path, name: &str) -> (ArtifactId, Bytes) {
        let output = ProjectCompiler::new().quiet(true).compile(project).unwrap();
        let (target, artifact) =
            output.artifact_ids().find(|(id, _)| id.source == source && id.name == name).unwrap();
        (target, artifact.get_deployed_bytecode_bytes().unwrap().into_owned())
    }

    #[test]
    fn local_storage_layout_targets_exact_artifact_and_imports() {
        let prj = TestProject::new("cast-storage-target", PathStyle::Dapptools);
        let base_path = prj.add_source("Base", "contract Base { uint256 baseValue; }");
        let unrelated_path = prj.add_source("Target", "contract Target { uint256 unrelated; }");
        let target_path = prj.add_source(
            "nested/Target",
            r#"
import "src/Base.sol";

contract Target is Base {
    uint256 value;

    function marker() external pure returns (bool) {
        return true;
    }
}
"#,
        );
        let project = load_project(&prj);
        let (target, address_code) = compile_target(&project, &target_path, "Target");
        let artifact_before = std::fs::read(&target.path).unwrap();
        let cache_before = std::fs::read(project.cache_path()).unwrap();

        let output = compile_target_storage_layout(&project, &target).unwrap();
        assert!(output.artifact_ids().any(|(id, _)| id.source == base_path));
        assert!(!output.artifact_ids().any(|(id, _)| id.source == unrelated_path));
        let artifact = find_target_artifact(output, &target, &address_code).unwrap();
        let labels = artifact
            .storage_layout
            .as_ref()
            .unwrap()
            .storage
            .iter()
            .map(|slot| slot.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["baseValue", "value"]);

        let artifact =
            compile_local_storage_layout(&project, &address_code, false, false).unwrap().unwrap();
        assert!(artifact.storage_layout.is_some());
        assert_eq!(std::fs::read(&target.path).unwrap(), artifact_before);
        assert_eq!(std::fs::read(project.cache_path()).unwrap(), cache_before);
    }

    #[test]
    fn local_storage_layout_rechecks_bytecode_after_source_change() {
        let prj = TestProject::new("cast-storage-source-change", PathStyle::Dapptools);
        let target_path = prj.add_source("Target", "contract Target { uint256 originalValue; }");
        let project = load_project(&prj);
        let (target, address_code) = compile_target(&project, &target_path, "Target");

        std::fs::write(
            &target_path,
            format!(
                "// SPDX-License-Identifier: MIT\npragma solidity ={SOLC_VERSION};\ncontract Target {{ uint256 changedValue; }}\n"
            ),
        )
        .unwrap();

        let output = compile_target_storage_layout(&project, &target).unwrap();
        assert!(find_target_artifact(output, &target, &address_code).is_none());
        assert!(
            compile_local_storage_layout(&project, &address_code, false, false).unwrap().is_none()
        );
    }

    #[test]
    fn local_storage_layout_preserves_compiler_profile() {
        let prj = TestProject::new("cast-storage-profile", PathStyle::Dapptools);
        let target_path = prj.add_source("Profiled", "contract Profiled { uint256 value; }");
        let mut config = Config::with_root(prj.root());
        config.additional_compiler_profiles = vec![SettingsOverrides {
            name: "optimized".to_string(),
            via_ir: Some(true),
            evm_version: None,
            optimizer: Some(true),
            optimizer_runs: Some(1),
            bytecode_hash: None,
        }];
        config.compilation_restrictions = vec![CompilationRestrictions {
            paths: GlobMatcher::from_str("src/Profiled.sol").unwrap(),
            version: None,
            compiler: None,
            via_ir: Some(true),
            bytecode_hash: None,
            min_optimizer_runs: None,
            optimizer_runs: Some(1),
            max_optimizer_runs: None,
            min_evm_version: None,
            evm_version: None,
            max_evm_version: None,
        }];
        let project = load_project_with_config(&prj, config);
        let (target, address_code) = compile_target(&project, &target_path, "Profiled");
        assert_eq!(target.profile, "optimized");

        let output = compile_target_storage_layout(&project, &target).unwrap();
        let (compiled, _) = output
            .artifact_ids()
            .find(|(id, artifact)| {
                same_artifact(id, &target) && has_deployed_code(artifact, &address_code)
            })
            .unwrap();
        assert_eq!(compiled.version, target.version);
        assert_eq!(compiled.profile, target.profile);
        assert!(find_target_artifact(output, &target, &address_code).is_some());
    }

    #[test]
    fn local_storage_layout_preserves_compiler_version_in_multi_version_project() {
        let prj = TestProject::new("cast-storage-multi-version", PathStyle::Dapptools);
        let old_path = prj.add_raw_source(
            "Old",
            &format!(
                "// SPDX-License-Identifier: MIT\npragma solidity ={OTHER_SOLC_VERSION};\ncontract Old {{ uint256 oldValue; }}\n"
            ),
        );
        let new_path = prj.add_raw_source(
            "New",
            &format!(
                "// SPDX-License-Identifier: MIT\npragma solidity ={SOLC_VERSION};\ncontract New {{ uint256 newValue; }}\n"
            ),
        );
        let mut config = Config::with_root(prj.root());
        config.solc = None;
        let project = load_project_with_config(&prj, config);
        let (target, address_code) = compile_target(&project, &old_path, "Old");
        assert_eq!(target.version, Version::parse(OTHER_SOLC_VERSION).unwrap());

        let output = compile_target_storage_layout(&project, &target).unwrap();
        assert!(!output.artifact_ids().any(|(id, _)| id.source == new_path));
        assert!(find_target_artifact(output, &target, &address_code).is_some());
        let artifact =
            compile_local_storage_layout(&project, &address_code, false, false).unwrap().unwrap();
        assert_eq!(artifact.storage_layout.unwrap().storage[0].label, "oldValue");
    }

    #[test]
    fn local_storage_layout_preserves_full_json_ast_ids() {
        let prj = TestProject::new("cast-storage-json-ast-ids", PathStyle::Dapptools);
        prj.add_source("First", "contract First { uint256 first; }");
        let target_path = prj.add_source("Target", "contract Target { uint256 value; }");
        let project = load_project(&prj);
        let (target, address_code) = compile_target(&project, &target_path, "Target");

        let targeted = find_target_artifact(
            compile_target_storage_layout(&project, &target).unwrap(),
            &target,
            &address_code,
        )
        .unwrap();
        let full =
            compile_local_storage_layout(&project, &address_code, true, false).unwrap().unwrap();

        assert_ne!(full.storage_layout, targeted.storage_layout);
        assert_eq!(full.storage_layout.unwrap().storage[0].label, "value");
    }

    #[test]
    fn local_storage_layout_uses_full_compile_with_build_info() {
        let prj = TestProject::new("cast-storage-build-info", PathStyle::Dapptools);
        let target_path = prj.add_source("Target", "contract Target { uint256 value; }");
        let mut config = Config::with_root(prj.root());
        config.build_info = true;
        let project = load_project_with_config(&prj, config);
        let (_, address_code) = compile_target(&project, &target_path, "Target");

        let artifact =
            compile_local_storage_layout(&project, &address_code, true, false).unwrap().unwrap();
        assert!(artifact.storage_layout.is_some());
    }

    #[test]
    fn local_storage_layout_uses_full_compile_without_cache() {
        let prj = TestProject::new("cast-storage-no-cache", PathStyle::Dapptools);
        let target_path = prj.add_source("Target", "contract Target { uint256 value; }");
        let project = load_project(&prj);
        let mut code_project = project.clone();
        code_project.no_artifacts = true;
        let (_, address_code) = compile_target(&code_project, &target_path, "Target");
        assert!(!project.cache_path().exists());

        let artifact =
            compile_local_storage_layout(&project, &address_code, true, false).unwrap().unwrap();
        assert!(artifact.storage_layout.is_some());
    }

    #[test]
    fn local_storage_layout_ignores_immutable_values() {
        let prj = TestProject::new("cast-storage-immutable", PathStyle::Dapptools);
        let target_path = prj.add_source(
            "Pinned",
            r#"
contract Pinned {
    address public immutable token;
    uint256 count;

    constructor(address token_) {
        token = token_;
    }
}
"#,
        );
        let project = load_project(&prj);
        let output = ProjectCompiler::new().quiet(true).compile(&project).unwrap();
        let (_, artifact) = output.artifact_ids().find(|(id, _)| id.source == target_path).unwrap();

        // Deploy-time code with `token` set to `address(1)`.
        let mut code = artifact.get_deployed_bytecode_bytes().unwrap().to_vec();
        let immutables = &artifact.deployed_bytecode.as_ref().unwrap().immutable_references;
        assert!(!immutables.is_empty());
        for offsets in immutables.values().flatten() {
            code[(offsets.start + offsets.length - 1) as usize] = 1;
        }
        let address_code = Bytes::from(code.clone());
        assert!(has_deployed_code(artifact, &address_code));

        for json in [false, true] {
            let artifact = compile_local_storage_layout(&project, &address_code, json, false)
                .unwrap()
                .unwrap();
            let labels = artifact
                .storage_layout
                .as_ref()
                .unwrap()
                .storage
                .iter()
                .map(|slot| slot.label.as_str())
                .collect::<Vec<_>>();
            assert_eq!(labels, ["count"]);
        }

        code[0] ^= 1;
        assert!(!has_deployed_code(artifact, &Bytes::from(code)));
    }

    #[test]
    fn local_storage_layout_requires_metadata_hash_for_immutables() {
        let prj = TestProject::new("cast-storage-immutable-no-hash", PathStyle::Dapptools);
        let target_path = prj.add_source(
            "Pinned",
            r#"
contract Pinned {
    address public immutable token;
    uint256 count;

    constructor(address token_) {
        token = token_;
    }
}
"#,
        );

        for cbor_metadata in [true, false] {
            let mut config = Config::with_root(prj.root());
            config.bytecode_hash = BytecodeHash::None;
            config.cbor_metadata = cbor_metadata;
            let project = load_project_with_config(&prj, config);
            let output = ProjectCompiler::new().quiet(true).compile(&project).unwrap();
            let (_, artifact) =
                output.artifact_ids().find(|(id, _)| id.source == target_path).unwrap();
            let mut code = artifact.get_deployed_bytecode_bytes().unwrap().to_vec();
            assert!(has_deployed_code(artifact, &Bytes::from(code.clone())));

            // Without a metadata hash, a different contract could share every other byte.
            let immutables = &artifact.deployed_bytecode.as_ref().unwrap().immutable_references;
            for offsets in immutables.values().flatten() {
                code[(offsets.start + offsets.length - 1) as usize] = 1;
            }
            let address_code = Bytes::from(code);
            assert!(!has_deployed_code(artifact, &address_code));
            for json in [false, true] {
                assert!(
                    compile_local_storage_layout(&project, &address_code, json, false)
                        .unwrap()
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn local_storage_layout_rejects_ambiguous_artifacts() {
        let prj = TestProject::new("cast-storage-ambiguous", PathStyle::Dapptools);
        let first_path = prj.add_source("First", "contract First { uint256 first; }");
        let second_path = prj.add_source("Second", "contract Second { uint256 second; }");
        let mut config = Config::with_root(prj.root());
        config.bytecode_hash = BytecodeHash::None;
        config.cbor_metadata = false;
        let project = load_project_with_config(&prj, config);
        let (_, address_code) = compile_target(&project, &first_path, "First");
        assert_eq!(compile_target(&project, &second_path, "Second").1, address_code);

        for json in [false, true] {
            let err =
                compile_local_storage_layout(&project, &address_code, json, false).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Deployed code matches multiple local contracts: src/First.sol:First, src/Second.sol:Second"
            );
        }
    }

    #[test]
    fn parse_storage_etherscan_api_key() {
        let args =
            StorageArgs::parse_from(["foundry-cli", "addr.eth", "--etherscan-api-key", "dummykey"]);
        assert_eq!(args.etherscan.key(), Some("dummykey".to_string()));

        unsafe {
            std::env::set_var("ETHERSCAN_API_KEY", "FXY");
        }
        let config = args.load_config().unwrap();
        unsafe {
            std::env::remove_var("ETHERSCAN_API_KEY");
        }
        assert_eq!(config.etherscan_api_key, Some("dummykey".to_string()));
        assert_eq!(config.get_etherscan_api_key(None).unwrap(), "dummykey".to_string());
    }

    #[test]
    fn etherscan_storage_layout_ignores_legacy_source_cache() {
        let cache_dir = tempfile::tempdir().unwrap();
        let source_address = Address::with_last_byte(1);
        // Older versions cached the sources of `cast storage <source_address> --proxy <other>`
        // here, so the directory can hold another implementation with the same contract name.
        let legacy =
            cache_dir.path().join("sources").join(source_address.to_string()).join("Token");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            legacy.join("Legacy.sol"),
            format!("pragma solidity ={OTHER_SOLC_VERSION}; contract Token {{ bool legacy; }}"),
        )
        .unwrap();

        let metadata = ContractMetadata {
            source_code: SourceCodeMetadata::SourceCode(format!(
                "pragma solidity ={SOLC_VERSION}; contract Token {{ uint256 value; }}"
            )),
            abi: "[]".to_string(),
            contract_name: "Token".to_string(),
            compiler_version: format!("v{SOLC_VERSION}"),
            optimization_used: 0,
            runs: 0,
            constructor_arguments: Default::default(),
            evm_version: String::new(),
            library: String::new(),
            license_type: String::new(),
            proxy: 0,
            implementation: None,
            swarm_source: String::new(),
        };
        let artifact = compile_etherscan_storage_layout(
            &metadata,
            source_address,
            Some(cache_dir.path()),
            None,
        )
        .unwrap();
        let labels = artifact
            .storage_layout
            .unwrap()
            .storage
            .into_iter()
            .map(|slot| slot.label)
            .collect::<Vec<_>>();
        assert_eq!(labels, ["value"]);
    }

    fn storage_record(slot: [u8; 32], offset: u8, ty: &str) -> StorageRecord {
        StorageRecord { slot, offset, r#type: ty.to_string(), reads: vec![], writes: vec![] }
    }

    #[test]
    fn inferred_kind_and_width_maps_evmole_types() {
        let cases = [
            ("uint256", InferredKind::Scalar, 32),
            ("uint8", InferredKind::Scalar, 1),
            ("uint160", InferredKind::Scalar, 20),
            ("int16", InferredKind::Scalar, 2),
            ("bool", InferredKind::Scalar, 1),
            ("address", InferredKind::Scalar, 20),
            ("bytes32", InferredKind::Scalar, 32),
            ("bytes4", InferredKind::Scalar, 4),
            ("bytes", InferredKind::Bytes, 32),
            ("string", InferredKind::Bytes, 32),
            ("mapping(address => uint256)", InferredKind::Map, 32),
            ("mapping(address => mapping(address => uint256))", InferredKind::Map, 32),
            ("uint256[]", InferredKind::DynArray, 32),
            ("string[]", InferredKind::DynArray, 32),
            ("unknown", InferredKind::Scalar, 32),
        ];
        for (ty, kind, width) in cases {
            let record = storage_record([0; 32], 0, ty);
            assert_eq!(inferred_kind_and_width(&record), (kind, width), "type {ty}");
        }
    }

    #[test]
    fn filters_dynamic_array_element_slots() {
        let base = [0u8; 32];
        let mut array_slot = [0u8; 32];
        array_slot[31] = 1;
        let element_slot =
            (U256::from_be_bytes(keccak256(array_slot).0) + U256::from(1)).to_be_bytes();
        let namespaced = [0x12; 32];
        let records = vec![
            storage_record(base, 0, "uint256[]"),
            storage_record(array_slot, 0, "mapping(uint256 => uint256)"),
            storage_record(element_slot, 0, "uint256"),
            storage_record(namespaced, 0, "uint256"),
        ];
        let filtered = filter_inferred_records(records);
        let slots = filtered.iter().map(|record| record.slot).collect::<Vec<_>>();
        assert_eq!(slots, [base, array_slot, namespaced]);
    }

    #[test]
    fn short_slot_drops_leading_zeros() {
        assert_eq!(short_slot(&B256::ZERO.to_string()), "0x0");
        assert_eq!(short_slot(&B256::with_last_byte(1).to_string()), "0x1");
        let hashed = B256::repeat_byte(0xab).to_string();
        assert_eq!(short_slot(&hashed), hashed);
    }

    #[test]
    fn address_from_storage_ref_extracts_address() {
        let address = Address::with_last_byte(0xaa);
        let storage = StorageRef { slot: [0; 32], offset: 0, size: 20 };
        assert_eq!(address_from_storage_ref(address.into_word(), &storage), Some(address));

        let mut shifted = [0u8; 32];
        shifted[0..20].copy_from_slice(address.as_slice());
        let storage = StorageRef { slot: [0; 32], offset: 12, size: 20 };
        assert_eq!(address_from_storage_ref(B256::from(shifted), &storage), Some(address));

        let storage = StorageRef { slot: [0; 32], offset: 0, size: 20 };
        assert_eq!(address_from_storage_ref(B256::ZERO, &storage), None);
    }

    fn forward_from(slot: &[u8; 32]) -> Vec<u8> {
        let mut code = vec![0x7f];
        code.extend_from_slice(slot);
        code.push(0x54);
        code.extend_from_slice(&hex!("365f5f375f5f365f845af400"));
        code
    }

    #[test]
    fn detects_standard_proxy_slots() {
        for (slot, kind) in [
            (EIP1967_IMPLEMENTATION_SLOT.0, ProxyKind::Eip1967),
            (EIP1822_IMPLEMENTATION_SLOT.0, ProxyKind::Eip1822),
            (OPENZEPPELIN_IMPLEMENTATION_SLOT.0, ProxyKind::OpenZeppelin),
        ] {
            let (detected, source) = detect_proxy(&forward_from(&slot)).unwrap();
            assert_eq!(detected, kind);
            assert!(matches!(source, Some(ProxySource::Storage(storage)) if storage.slot == slot));
        }

        let (kind, source) = detect_proxy(&forward_from(&[0; 32])).unwrap();
        assert_eq!(kind, ProxyKind::Delegatecall);
        assert!(matches!(source, Some(ProxySource::Storage(_))));
    }

    #[test]
    fn detects_minimal_proxies() {
        let address = [0x11; 20];
        let mut code = hex!("363d3d373d3d3d363d73").to_vec();
        code.extend_from_slice(&address);
        code.extend_from_slice(&hex!("5af43d82803e903d91602b57fd5bf3"));
        let (kind, source) = detect_proxy(&code).unwrap();
        assert_eq!(kind, ProxyKind::Minimal);
        assert!(matches!(source, Some(ProxySource::Address(a)) if a == address));

        let mut code = hex!("365f5f375f5f365f73").to_vec();
        code.extend_from_slice(&address);
        code.extend_from_slice(&hex!("5af43d5f5f3e6029573d5ffd5b3d5ff3"));
        let (kind, source) = detect_proxy(&code).unwrap();
        assert_eq!(kind, ProxyKind::Minimal);
        assert!(matches!(source, Some(ProxySource::Address(a)) if a == address));
    }

    #[test]
    fn detects_eip7702_delegation() {
        let address = [0x22; 20];
        let mut code = hex!("ef0100").to_vec();
        code.extend_from_slice(&address);
        let (kind, source) = detect_proxy(&code).unwrap();
        assert_eq!(kind, ProxyKind::Eip7702);
        assert!(matches!(source, Some(ProxySource::Eip7702(a)) if a == address));
    }

    #[test]
    fn detects_beacon_proxy() {
        let beacon = [0x33; 20];
        let mut code = hex!("635c60da1b60e01b608052602060806004608073").to_vec();
        code.extend_from_slice(&beacon);
        code.extend_from_slice(&hex!("5afa50365f5f375f5f365f6080515af400"));
        let (kind, source) = detect_proxy(&code).unwrap();
        assert_eq!(kind, ProxyKind::Beacon);
        assert!(matches!(
            source,
            Some(ProxySource::Call {
                address: ProxyValue::Constant(a),
                selector: Some(selector),
                args,
            }) if a == beacon && selector == BEACON_IMPLEMENTATION_SELECTOR && args.is_empty()
        ));
    }

    #[test]
    fn detects_diamond_proxy() {
        // Forwards to `sload(keccak256(msg.sig . 1))`, a target per selector.
        let code = hex!("5f3563ffffffff60e01b165f52600160205260405f2054365f5f375f5f365f845af400");
        let (kind, source) = detect_proxy(&code).unwrap();
        assert_eq!(kind, ProxyKind::Diamond);
        assert!(source.is_none());
    }

    #[test]
    fn plain_code_is_not_a_proxy() {
        assert_eq!(detect_proxy(&hex!("5f5ff3")), None);
        assert_eq!(detect_proxy(&[]), None);
    }

    /// Branches on a storage read between two forwarding sources: the probe forks on the
    /// outside value and reports both destinations.
    fn ambiguous_proxy_code(second: &str) -> Vec<u8> {
        let mut code = hex!("600054602757").to_vec();
        code.extend_from_slice(&hex!(
            "731111111111111111111111111111111111111111365f5f375f5f365f845af4005b"
        ));
        code.extend_from_slice(&hex::decode(second).unwrap());
        code
    }

    #[test]
    fn rejects_ambiguous_proxy_sources() {
        let two_literals = ambiguous_proxy_code(
            "732222222222222222222222222222222222222222365f5f375f5f365f845af400",
        );
        let (kind, source) = detect_proxy(&two_literals).unwrap();
        assert_eq!(kind, ProxyKind::Delegatecall);
        assert!(source.is_none());

        let literal_and_diamond = ambiguous_proxy_code(
            "5f3563ffffffff60e01b165f52600160205260405f2054365f5f375f5f365f845af400",
        );
        let (kind, source) = detect_proxy(&literal_and_diamond).unwrap();
        assert_eq!(kind, ProxyKind::Diamond);
        assert!(source.is_none());
    }

    #[tokio::test]
    async fn ambiguous_proxy_sources_reject_layout_inference() {
        use alloy_provider::{ProviderBuilder, mock::Asserter};

        let asserter = Asserter::new();
        let provider =
            ProviderBuilder::<_, _, AnyNetwork>::default().connect_mocked_client(asserter.clone());
        let code = ambiguous_proxy_code(
            "732222222222222222222222222222222222222222365f5f375f5f365f845af400",
        );
        let err =
            resolve_layout_source(&provider, Address::ZERO, Address::ZERO, Bytes::from(code), None)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("no single implementation to follow"), "{err}");
        assert!(asserter.requests().is_empty());
    }

    #[tokio::test]
    async fn proxy_chain_reads_storage_from_the_original_address() {
        use alloy_provider::{ProviderBuilder, mock::Asserter};

        let clone = Address::with_last_byte(0xaa);
        let proxy = Address::repeat_byte(0xbb);
        let implementation = Address::with_last_byte(0xcc);

        // An EIP-1167 clone delegates to an EIP-1967 proxy. Delegatecalls keep the
        // clone's storage, so the proxy reads its implementation slot from the clone.
        let mut clone_code = hex!("363d3d373d3d3d363d73").to_vec();
        clone_code.extend_from_slice(proxy.as_slice());
        clone_code.extend_from_slice(&hex!("5af43d82803e903d91602b57fd5bf3"));
        let proxy_code = forward_from(&EIP1967_IMPLEMENTATION_SLOT.0);
        let implementation_code = hex!("5f5ff3").to_vec();

        let asserter = Asserter::new();
        asserter.push_success(&Bytes::from(proxy_code));
        asserter.push_success(&implementation.into_word());
        asserter.push_success(&Bytes::from(implementation_code.clone()));

        let provider =
            ProviderBuilder::<_, _, AnyNetwork>::default().connect_mocked_client(asserter.clone());
        let resolved =
            resolve_layout_source(&provider, clone, clone, Bytes::from(clone_code), None)
                .await
                .unwrap();
        assert_eq!(resolved, Bytes::from(implementation_code));

        let requests = asserter.take_requests();
        let storage_request =
            requests.iter().find(|request| request.method() == "eth_getStorageAt").unwrap();
        let params: serde_json::Value =
            serde_json::from_str(storage_request.params().unwrap().get()).unwrap();
        assert_eq!(
            params[0].as_str().unwrap().to_lowercase(),
            format!("{clone:#x}").to_lowercase()
        );
    }

    #[tokio::test]
    async fn proxy_implementation_without_code_is_rejected() {
        use alloy_provider::{ProviderBuilder, mock::Asserter};

        let proxy = Address::repeat_byte(0xbb);
        let implementation = Address::with_last_byte(0xcc);
        let proxy_code = forward_from(&EIP1967_IMPLEMENTATION_SLOT.0);

        let asserter = Asserter::new();
        asserter.push_success(&implementation.into_word());
        asserter.push_success(&Bytes::new());

        let provider =
            ProviderBuilder::<_, _, AnyNetwork>::default().connect_mocked_client(asserter.clone());
        let err = resolve_layout_source(&provider, proxy, proxy, Bytes::from(proxy_code), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("has no deployed code"), "{err}");
    }
}
