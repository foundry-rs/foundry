use self::ContractArtifactField as Caf;
use alloy_json_abi::{Event, EventParam, InternalType, JsonAbi, Param};
use alloy_primitives::map::IndexMap;
use clap::Parser;
use comfy_table::{
    Cell, Table,
    presets::{ASCII_FULL, ASCII_MARKDOWN},
};
use eyre::{Result, eyre};
use foundry_cli::{
    opts::{BuildOpts, CompilerOpts},
    utils::LoadConfig,
};
use foundry_common::{
    compile::{PathOrContractInfo, ProjectCompiler},
    find_matching_contract_artifact, find_target_path, namespaced_storage, shell,
};
use foundry_compilers::{
    ProjectCompileOutput,
    artifacts::{
        StorageLayout,
        output_selection::{
            BytecodeOutputSelection, ContractOutputSelection, ContractOutputSelection as Cos,
            DeployedBytecodeOutputSelection, EvmOutputSelection, EvmOutputSelection as Eos,
            EwasmOutputSelection, OutputSelection,
        },
    },
    solc::{SolcCompiler, SolcLanguage},
    svm_untagged,
};
use itertools::Itertools;
use path_slash::PathExt;
use regex::Regex;
use serde_json::{Map, Value};
use solar::sema::{hir, interface::source_map::FileName};
use std::{collections::BTreeMap, fmt, ops::ControlFlow, path::Path, str::FromStr, sync::LazyLock};

/// CLI arguments for `forge inspect`.
#[derive(Clone, Debug, Parser)]
pub struct InspectArgs {
    /// The identifier of the contract to inspect in the form `(<path>:)?<contractname>`.
    #[arg(value_parser = PathOrContractInfo::from_str)]
    pub contract: PathOrContractInfo,

    /// The contract artifact field to inspect.
    #[arg(value_enum)]
    pub field: ContractArtifactField,

    /// All build arguments are supported
    #[command(flatten)]
    build: BuildOpts,

    /// Whether to remove comments when inspecting `ir` and `irOptimized` artifact fields.
    #[arg(long, short, help_heading = "Display options")]
    pub strip_yul_comments: bool,

    /// Whether to wrap the table to the terminal width.
    #[arg(long, short, help_heading = "Display options")]
    pub wrap: bool,
}

impl InspectArgs {
    pub fn run(self) -> Result<()> {
        let Self { contract, field, build, strip_yul_comments, wrap } = self;

        trace!(target: "forge", ?field, ?contract, "running forge inspect");

        let user_extra_output = !build.compiler.extra_output.is_empty()
            || !build.compiler.extra_output_files.is_empty();

        // Map field to ContractOutputSelection
        let mut cos = build.compiler.extra_output;
        if !field.can_skip_field() && !cos.iter().any(|selected| field == *selected) {
            cos.push(field.try_into()?);
        }

        // Run Optimized?
        let optimized = if field == ContractArtifactField::AssemblyOptimized {
            Some(true)
        } else {
            build.compiler.optimize
        };

        // Build modified Args
        let modified_build_args = BuildOpts {
            compiler: CompilerOpts { extra_output: cos, optimize: optimized, ..build.compiler },
            ..build
        };

        // Build the project
        let config = modified_build_args.load_config_with_dependencies()?;
        let mut project = config.project()?;
        if !user_extra_output
            && !project.build_info
            && let Some(selection) = field.inspect_output_selection()
        {
            project.no_artifacts = true;
            project
                .update_output_selection(|output_selection| *output_selection = selection.clone());
        }
        let target_path = find_target_path(&project, &contract)?;
        if field == ContractArtifactField::Linearization && !is_solidity_source(&target_path) {
            eyre::bail!(
                "linearization inspection is only supported for Solidity contracts (.sol targets)"
            );
        }
        let mut compiler = ProjectCompiler::new()
            .external_compilers(&config)
            .external_artifacts(false)
            .target_files([target_path.clone()])
            .dynamic_test_linking(
                // Dynamic linking rewrites test contracts, so only reuse its cache for others.
                config.dynamic_test_linking && !project.paths.is_test(&target_path),
            )
            .quiet(true);
        if project.no_artifacts
            && project.cached
            && !config.force
            && is_solidity_source(&target_path)
            && project.artifacts.additional_files == Default::default()
            // Cached artifacts do not retain compiler diagnostics.
            && !config.deny.warnings()
        {
            project.no_artifacts = false;
            if field != ContractOutputSelection::Abi {
                project.update_output_selection(|selection| {
                    *selection =
                        std::mem::take(selection).with_output("*", "*", ["abi".to_string()]);
                });
            }
            compiler = compiler.cache_abi();
        }
        let mut output = compiler.compile(&project)?;

        // The build normalizes settings with the version its job resolved to, which an artifact
        // built by Solar doesn't record.
        let job_version = output
            .artifact_ids()
            .find(|(id, _)| {
                id.source == target_path && contract.name().is_none_or(|n| id.name == n)
            })
            .map(|(id, _)| svm_untagged(&id.version).unwrap_or(id.version));

        // Find the artifact
        let artifact = find_matching_contract_artifact(&mut output, &target_path, contract.name())?;

        // Match on ContractArtifactFields and pretty-print
        match field {
            ContractArtifactField::Artifact => {
                print_json(&artifact)?;
            }
            ContractArtifactField::Abi => {
                let abi = artifact.abi.as_ref().ok_or_else(|| missing_error("ABI"))?;
                print_abi(abi, wrap)?;
            }
            ContractArtifactField::Bytecode => {
                print_json_str(&artifact.bytecode, Some("object"))?;
            }
            ContractArtifactField::DeployedBytecode => {
                print_json_str(&artifact.deployed_bytecode, Some("object"))?;
            }
            ContractArtifactField::Assembly | ContractArtifactField::AssemblyOptimized => {
                print_json_str(&artifact.assembly, None)?;
            }
            ContractArtifactField::LegacyAssembly => {
                print_json_str(&artifact.legacy_assembly, None)?;
            }
            ContractArtifactField::MethodIdentifiers => {
                print_method_identifiers(&artifact.method_identifiers, wrap)?;
            }
            ContractArtifactField::GasEstimates => {
                print_json(&artifact.gas_estimates)?;
            }
            ContractArtifactField::StorageLayout => {
                let mut layout =
                    artifact.storage_layout.ok_or_else(|| missing_error("storage layout"))?;
                let compiler = output.parser_mut().solc_mut().compiler_mut();
                if is_solidity_source(&target_path) && namespaced_storage::has_annotations(compiler)
                {
                    compiler.enter_mut(|compiler| {
                        namespaced_storage::lower(compiler)?;
                        let gcx = compiler.gcx();
                        let target = find_target_contract(&gcx.hir, &target_path, contract.name())?;
                        namespaced_storage::extend_storage_layout(
                            &mut layout,
                            gcx,
                            project.root(),
                            target,
                        )
                    })?;
                }
                print_storage_layout(Some(&layout), "storage layout", wrap)?;
            }
            ContractArtifactField::TransientStorageLayout => {
                print_storage_layout(
                    artifact.transient_storage_layout.as_ref(),
                    "transient storage layout",
                    wrap,
                )?;
            }
            ContractArtifactField::DevDoc => {
                print_json(&artifact.devdoc)?;
            }
            ContractArtifactField::Ir => {
                print_yul(artifact.ir.as_deref(), strip_yul_comments)?;
            }
            ContractArtifactField::IrOptimized => {
                print_yul(artifact.ir_optimized.as_deref(), strip_yul_comments)?;
            }
            ContractArtifactField::Metadata => {
                print_json(&artifact.metadata)?;
            }
            ContractArtifactField::UserDoc => {
                print_json(&artifact.userdoc)?;
            }
            ContractArtifactField::Ewasm => {
                let ewasm = artifact.ewasm.as_ref().ok_or_else(|| missing_error("EWASM output"))?;
                print_json_str(ewasm, None)?;
            }
            ContractArtifactField::Errors => {
                let out = artifact.abi.as_ref().map_or(Map::new(), parse_errors);
                print_errors_events(&out, true, wrap)?;
            }
            ContractArtifactField::Events => {
                let out = artifact.abi.as_ref().map_or(Map::new(), parse_events);
                print_errors_events(&out, false, wrap)?;
            }
            ContractArtifactField::StandardJson => {
                let version = match (job_version, &project.compiler.solc) {
                    (Some(version), _) => Some(version),
                    (None, Some(SolcCompiler::Specific(solc))) => Some(solc.version.clone()),
                    (None, _) => artifact
                        .metadata
                        .as_ref()
                        .map(|metadata| metadata.compiler.version.parse())
                        .transpose()?,
                };
                let standard_json = if let Some(version) = version {
                    let mut standard_json =
                        project.standard_json_input(&target_path)?.normalize_evm_version(&version);
                    standard_json.settings.sanitize(&version, SolcLanguage::Solidity);
                    standard_json
                } else {
                    project.standard_json_input(&target_path)?
                };
                print_json(&standard_json)?;
            }
            ContractArtifactField::Libraries => {
                let all_libs: Vec<String> = artifact
                    .all_link_references()
                    .into_iter()
                    .flat_map(|(path, libs)| {
                        libs.into_keys().map(move |lib| format!("{path}:{lib}"))
                    })
                    .collect();
                if shell::is_json() {
                    return print_json(&all_libs);
                }
                sh_status!("Dynamically linked libraries:")?;
                for lib in &all_libs {
                    sh_println!("{lib}")?;
                }
            }
            ContractArtifactField::Linearization => {
                print_linearization(
                    &mut output,
                    project.root(),
                    &target_path,
                    contract.name(),
                    wrap,
                )?;
            }
        };

        Ok(())
    }
}

fn parse_errors(abi: &JsonAbi) -> Map<String, Value> {
    collect_signatures(abi.errors().map(|error| {
        let display = format!("{}({})", error.name, get_ty_sig(&error.inputs));
        (display, error.signature(), Some(format!("{:x}", error.selector())))
    }))
}

fn parse_events(abi: &JsonAbi) -> Map<String, Value> {
    collect_signatures(abi.events().map(|event| {
        let display = format!("{}({})", event.name, parse_event_params(&event.inputs));
        (display, event.signature(), event_topic(event))
    }))
}

/// Uses canonical ABI signatures when a display name refers to distinct signatures.
fn collect_signatures(
    items: impl Iterator<Item = (String, String, Option<String>)>,
) -> Map<String, Value> {
    let mut groups = IndexMap::<_, Vec<_>>::default();
    for (display, signature, selector) in items {
        groups.entry(display).or_default().push((signature, selector));
    }

    let mut out = Map::new();
    let mut anonymous = Vec::new();
    for (display, signatures) in groups {
        let use_display = signatures.iter().map(|(signature, _)| signature).all_equal();
        for (signature, selector) in signatures {
            let label = if use_display { display.clone() } else { signature };
            if let Some(selector) = selector {
                out.insert(label, Value::String(selector));
            } else {
                anonymous.push(label.clone());
                out.entry(label).or_insert(Value::Null);
            }
        }
    }

    // An ordinary event can claim the same label, even from a different display group.
    for label in anonymous {
        if !out[&label].is_null() {
            out.insert(format!("{label} anonymous"), Value::Null);
        }
    }
    out
}

/// Returns topic0 for non-anonymous events. Anonymous events have no signature topic.
fn event_topic(ev: &Event) -> Option<String> {
    (!ev.anonymous).then(|| ev.selector().to_string())
}

fn parse_event_params(ev_params: &[EventParam]) -> String {
    ev_params
        .iter()
        .map(|p| {
            if let Some(ty) = p.internal_type() {
                return internal_ty(ty);
            }
            p.ty.clone()
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn print_abi(abi: &JsonAbi, should_wrap: bool) -> Result<()> {
    if shell::is_json() {
        return print_json(abi);
    }

    let headers = vec![Cell::new("Type"), Cell::new("Signature"), Cell::new("Selector")];
    print_table(
        headers,
        |table| {
            // Print events
            for ev in abi.events.values().flatten() {
                let types = parse_event_params(&ev.inputs);
                let signature = if ev.anonymous {
                    format!("{}({}) anonymous", ev.name, types)
                } else {
                    format!("{}({})", ev.name, types)
                };
                let selector = event_topic(ev).unwrap_or_default();
                table.add_row(["event", &signature, &selector]);
            }

            // Print errors
            for er in abi.errors.values().flatten() {
                let selector = er.selector().to_string();
                table.add_row([
                    "error",
                    &format!("{}({})", er.name, get_ty_sig(&er.inputs)),
                    &selector,
                ]);
            }

            // Print functions
            for func in abi.functions.values().flatten() {
                let selector = func.selector().to_string();
                let state_mut = func.state_mutability.as_json_str();
                let func_sig = if func.outputs.is_empty() {
                    format!("{}({}) {state_mut}", func.name, get_ty_sig(&func.inputs))
                } else {
                    format!(
                        "{}({}) {state_mut} returns ({})",
                        func.name,
                        get_ty_sig(&func.inputs),
                        get_ty_sig(&func.outputs)
                    )
                };
                table.add_row(["function", &func_sig, &selector]);
            }

            if let Some(constructor) = abi.constructor() {
                let state_mut = constructor.state_mutability.as_json_str();
                table.add_row([
                    "constructor",
                    &format!("constructor({}) {state_mut}", get_ty_sig(&constructor.inputs)),
                    "",
                ]);
            }

            if let Some(fallback) = &abi.fallback {
                let state_mut = fallback.state_mutability.as_json_str();
                table.add_row(["fallback", &format!("fallback() {state_mut}"), ""]);
            }

            if let Some(receive) = &abi.receive {
                let state_mut = receive.state_mutability.as_json_str();
                table.add_row(["receive", &format!("receive() {state_mut}"), ""]);
            }
        },
        should_wrap,
    )
}

fn get_ty_sig(inputs: &[Param]) -> String {
    inputs
        .iter()
        .map(|p| {
            if let Some(ty) = p.internal_type() {
                return internal_ty(ty);
            }
            p.ty.clone()
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn internal_ty(ty: &InternalType) -> String {
    let contract_ty =
        |c: Option<&str>, ty: &String| c.map_or_else(|| ty.clone(), |c| format!("{c}.{ty}"));
    match ty {
        InternalType::AddressPayable(addr) => addr.clone(),
        InternalType::Contract(contract) => contract.clone(),
        InternalType::Enum { contract, ty } => contract_ty(contract.as_deref(), ty),
        InternalType::Struct { contract, ty } => contract_ty(contract.as_deref(), ty),
        InternalType::Other { contract, ty } => contract_ty(contract.as_deref(), ty),
    }
}

pub fn print_storage_layout(
    storage_layout: Option<&StorageLayout>,
    field: &str,
    should_wrap: bool,
) -> Result<()> {
    let Some(storage_layout) = storage_layout else {
        return Err(missing_error(field));
    };

    if shell::is_json() {
        return print_json(&storage_layout);
    }

    let headers = vec![
        Cell::new("Name"),
        Cell::new("Type"),
        Cell::new("Slot"),
        Cell::new("Offset"),
        Cell::new("Bytes"),
        Cell::new("Contract"),
    ];

    print_table(
        headers,
        |table| {
            for slot in &storage_layout.storage {
                let storage_type = storage_layout.types.get(&slot.storage_type);
                table.add_row([
                    slot.label.as_str(),
                    storage_type.map_or("?", |t| &t.label),
                    &slot.slot,
                    &slot.offset.to_string(),
                    storage_type.map_or("?", |t| &t.number_of_bytes),
                    &slot.contract,
                ]);
            }
        },
        should_wrap,
    )
}

fn print_method_identifiers(
    method_identifiers: &Option<BTreeMap<String, String>>,
    should_wrap: bool,
) -> Result<()> {
    let Some(method_identifiers) = method_identifiers else {
        return Err(missing_error("method identifiers"));
    };

    if shell::is_json() {
        return print_json(method_identifiers);
    }

    let headers = vec![Cell::new("Method"), Cell::new("Identifier")];

    print_table(
        headers,
        |table| {
            for (method, identifier) in method_identifiers {
                table.add_row([method.as_str(), identifier.as_str()]);
            }
        },
        should_wrap,
    )
}

fn print_errors_events(map: &Map<String, Value>, is_err: bool, should_wrap: bool) -> Result<()> {
    if shell::is_json() {
        return print_json(map);
    }

    let headers = if is_err {
        vec![Cell::new("Error"), Cell::new("Selector")]
    } else {
        vec![Cell::new("Event"), Cell::new("Topic")]
    };
    print_table(
        headers,
        |table| {
            for (method, selector) in map {
                table.add_row([method.as_str(), selector.as_str().unwrap_or("")]);
            }
        },
        should_wrap,
    )
}

fn print_table(
    headers: Vec<Cell>,
    add_rows: impl FnOnce(&mut Table),
    should_wrap: bool,
) -> Result<()> {
    let mut table = Table::new();
    if shell::is_markdown() {
        table.load_style(ASCII_MARKDOWN);
    } else {
        table.load_style(ASCII_FULL.with_rounded_corners());
    }
    table.set_header(headers);
    if should_wrap {
        table.set_content_arrangement(comfy_table::ContentArrangement::Dynamic);
    }
    add_rows(&mut table);
    sh_println!("\n{table}\n")?;
    Ok(())
}

fn print_linearization(
    output: &mut ProjectCompileOutput,
    root: &Path,
    target_path: &Path,
    target_name: Option<&str>,
    should_wrap: bool,
) -> Result<()> {
    let mut chain = Vec::new();
    let mut lowered = false;
    let compiler = output.parser_mut().solc_mut().compiler_mut();
    compiler.enter_mut(|compiler| -> Result<()> {
        let Ok(ControlFlow::Continue(())) = compiler.lower_asts() else { return Ok(()) };
        lowered = true;

        let hir = &compiler.gcx().hir;
        let target_contract = find_target_contract(hir, target_path, target_name)?;

        for (order, base_id) in hir.contract(target_contract).linearized_bases.iter().enumerate() {
            let contract = hir.contract(*base_id);
            let source = hir.source(contract.source);
            let FileName::Real(path) = &source.file.name else { continue };
            let path = path.strip_prefix(root).unwrap_or(path);
            chain.push((
                order,
                path.to_slash_lossy().into_owned(),
                contract.name.as_str().to_string(),
            ));
        }

        Ok(())
    })?;

    // `compiler.sess()` inside of `ProjectCompileOutput` is built with `with_buffer_emitter`.
    let diags = compiler.sess().dcx.emitted_diagnostics().unwrap();
    if compiler.sess().dcx.has_errors().is_err() {
        eyre::bail!("{diags}");
    }
    let _ = sh_eprint!("{diags}");
    if !lowered {
        eyre::bail!(
            "unable to inspect linearization: failed to lower Solidity ASTs for `{}`",
            target_path.display()
        );
    }

    if shell::is_json() {
        let contracts = chain
            .into_iter()
            .map(|(order, source, contract)| {
                serde_json::json!({
                    "order": order,
                    "source": source,
                    "contract": contract,
                })
            })
            .collect::<Vec<_>>();
        return print_json(&contracts);
    }

    let headers = vec![Cell::new("Order"), Cell::new("Source"), Cell::new("Contract")];
    print_table(
        headers,
        |table| {
            for (order, source, contract) in &chain {
                table.add_row([order.to_string(), source.clone(), contract.clone()]);
            }
        },
        should_wrap,
    )
}

/// Returns the single contract named `target_name`, or the only contract, in `target_path`.
fn find_target_contract(
    hir: &hir::Hir<'_>,
    target_path: &Path,
    target_name: Option<&str>,
) -> Result<hir::ContractId> {
    let matching_contracts = hir
        .contract_ids()
        .filter(|id| {
            let contract = hir.contract(*id);
            if let Some(target_name) = target_name
                && contract.name.as_str() != target_name
            {
                return false;
            }

            matches!(
                &hir.source(contract.source).file.name,
                FileName::Real(path) if path == target_path
            )
        })
        .collect::<Vec<_>>();

    match matching_contracts.as_slice() {
        [id] => Ok(*id),
        [] => {
            if let Some(target_name) = target_name {
                eyre::bail!(
                    "Could not find contract `{target_name}` in `{}`",
                    target_path.display()
                );
            }
            eyre::bail!("Could not find contract in `{}`", target_path.display());
        }
        _ => {
            eyre::bail!(
                "Multiple contracts found in the same file, please specify the target <path>:<contract> or <contract>"
            );
        }
    }
}

/// Contract level output selection
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContractArtifactField {
    Artifact,
    Abi,
    Bytecode,
    DeployedBytecode,
    Assembly,
    AssemblyOptimized,
    LegacyAssembly,
    MethodIdentifiers,
    GasEstimates,
    StorageLayout,
    TransientStorageLayout,
    DevDoc,
    Ir,
    IrOptimized,
    Metadata,
    UserDoc,
    Ewasm,
    Errors,
    Events,
    StandardJson,
    Libraries,
    Linearization,
}

macro_rules! impl_value_enum {
    (enum $name:ident { $($field:ident => $main:literal $(| $alias:literal)*),+ $(,)? }) => {
        impl $name {
            /// All the variants of this enum.
            pub const ALL: &'static [Self] = &[$(Self::$field),+];

            /// Returns the string representation of `self`.
            pub const fn as_str(&self) -> &'static str {
                match self {
                    $(
                        Self::$field => $main,
                    )+
                }
            }

            /// Returns all the aliases of `self`.
            pub const fn aliases(&self) -> &'static [&'static str] {
                match self {
                    $(
                        Self::$field => &[$($alias),*],
                    )+
                }
            }
        }

        impl ::clap::ValueEnum for $name {
            fn value_variants<'a>() -> &'a [Self] {
                Self::ALL
            }

            fn to_possible_value(&self) -> Option<::clap::builder::PossibleValue> {
                Some(::clap::builder::PossibleValue::new(Self::as_str(self)).aliases(Self::aliases(self)))
            }

            fn from_str(input: &str, ignore_case: bool) -> Result<Self, String> {
                let _ = ignore_case;
                <Self as ::std::str::FromStr>::from_str(input)
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $(
                        $main $(| $alias)* => Ok(Self::$field),
                    )+
                    _ => Err(format!(concat!("Invalid ", stringify!($name), " value: {}"), s)),
                }
            }
        }
    };
}

impl_value_enum! {
    enum ContractArtifactField {
        Artifact          => "artifact" | "artifactJson" | "artifact-json" | "artifact_json"
                             | "output",
        Abi               => "abi",
        Bytecode          => "bytecode" | "bytes" | "b",
        DeployedBytecode  => "deployedBytecode" | "deployed_bytecode" | "deployed-bytecode"
                             | "deployed" | "deployedbytecode",
        Assembly          => "assembly" | "asm",
        LegacyAssembly    => "legacyAssembly" | "legacyassembly" | "legacy_assembly",
        AssemblyOptimized => "assemblyOptimized" | "asmOptimized" | "assemblyoptimized"
                             | "assembly_optimized" | "asmopt" | "assembly-optimized"
                             | "asmo" | "asm-optimized" | "asmoptimized" | "asm_optimized",
        MethodIdentifiers => "methodIdentifiers" | "methodidentifiers" | "methods"
                             | "method_identifiers" | "method-identifiers" | "mi",
        GasEstimates      => "gasEstimates" | "gas" | "gas_estimates" | "gas-estimates"
                             | "gasestimates",
        StorageLayout     => "storageLayout" | "storage_layout" | "storage-layout"
                             | "storagelayout" | "storage",
        TransientStorageLayout => "transientStorageLayout" | "transient_storage_layout"
                             | "transient-storage-layout" | "transientstoragelayout"
                             | "transientStorage" | "transient-storage" | "transient_storage"
                             | "transientstorage" | "transient" | "tsl",
        DevDoc            => "devdoc" | "dev-doc" | "devDoc",
        Ir                => "ir" | "iR" | "IR",
        IrOptimized       => "irOptimized" | "ir-optimized" | "iroptimized" | "iro" | "iropt",
        Metadata          => "metadata" | "meta",
        UserDoc           => "userdoc" | "userDoc" | "user-doc",
        Ewasm             => "ewasm" | "e-wasm",
        Errors            => "errors" | "er",
        Events            => "events" | "ev",
        StandardJson      => "standardJson" | "standard-json" | "standard_json",
        Libraries         => "libraries" | "lib" | "libs",
        Linearization     => "linearization" | "linearizedInheritance"
                             | "linearized-inheritance" | "linearized_inheritance"
                             | "linearizedBases" | "linearized-bases" | "linearized_bases",
    }
}

impl TryFrom<ContractArtifactField> for ContractOutputSelection {
    type Error = eyre::Error;

    fn try_from(field: ContractArtifactField) -> Result<Self, Self::Error> {
        match field {
            Caf::Artifact => Err(eyre!("Artifact is not supported for ContractOutputSelection")),
            Caf::Abi => Ok(Self::Abi),
            Caf::Bytecode => {
                Ok(Self::Evm(EvmOutputSelection::ByteCode(BytecodeOutputSelection::All)))
            }
            Caf::DeployedBytecode => Ok(Self::Evm(EvmOutputSelection::DeployedByteCode(
                DeployedBytecodeOutputSelection::All,
            ))),
            Caf::Assembly | Caf::AssemblyOptimized => Ok(Self::Evm(EvmOutputSelection::Assembly)),
            Caf::LegacyAssembly => Ok(Self::Evm(EvmOutputSelection::LegacyAssembly)),
            Caf::MethodIdentifiers => Ok(Self::Evm(EvmOutputSelection::MethodIdentifiers)),
            Caf::GasEstimates => Ok(Self::Evm(EvmOutputSelection::GasEstimates)),
            Caf::StorageLayout => Ok(Self::StorageLayout),
            Caf::TransientStorageLayout => Ok(Self::TransientStorageLayout),
            Caf::DevDoc => Ok(Self::DevDoc),
            Caf::Ir => Ok(Self::Ir),
            Caf::IrOptimized => Ok(Self::IrOptimized),
            Caf::Metadata => Ok(Self::Metadata),
            Caf::UserDoc => Ok(Self::UserDoc),
            Caf::Ewasm => Ok(Self::Ewasm(EwasmOutputSelection::All)),
            Caf::Errors => Ok(Self::Abi),
            Caf::Events => Ok(Self::Abi),
            Caf::StandardJson => {
                Err(eyre!("StandardJson is not supported for ContractOutputSelection"))
            }
            Caf::Libraries => Err(eyre!("Libraries is not supported for ContractOutputSelection")),
            Caf::Linearization => {
                Err(eyre!("Linearization is not supported for ContractOutputSelection"))
            }
        }
    }
}

impl PartialEq<ContractOutputSelection> for ContractArtifactField {
    fn eq(&self, other: &ContractOutputSelection) -> bool {
        matches!(
            (self, other),
            (Self::Abi | Self::Events | Self::Errors, Cos::Abi)
                | (Self::Bytecode, Cos::Evm(Eos::ByteCode(_)))
                | (Self::DeployedBytecode, Cos::Evm(Eos::DeployedByteCode(_)))
                | (Self::Assembly | Self::AssemblyOptimized, Cos::Evm(Eos::Assembly))
                | (Self::LegacyAssembly, Cos::Evm(Eos::LegacyAssembly))
                | (Self::MethodIdentifiers, Cos::Evm(Eos::MethodIdentifiers))
                | (Self::GasEstimates, Cos::Evm(Eos::GasEstimates))
                | (Self::StorageLayout, Cos::StorageLayout)
                | (Self::TransientStorageLayout, Cos::TransientStorageLayout)
                | (Self::DevDoc, Cos::DevDoc)
                | (Self::Ir, Cos::Ir)
                | (Self::IrOptimized, Cos::IrOptimized)
                | (Self::Metadata, Cos::Metadata)
                | (Self::UserDoc, Cos::UserDoc)
                | (Self::Ewasm, Cos::Ewasm(_))
        )
    }
}

impl fmt::Display for ContractArtifactField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ContractArtifactField {
    /// Returns true if this field does not need to be passed to the compiler.
    pub const fn can_skip_field(&self) -> bool {
        matches!(
            self,
            Self::Artifact
                | Self::Bytecode
                | Self::DeployedBytecode
                | Self::StandardJson
                | Self::Libraries
                | Self::Linearization
        )
    }

    fn inspect_output_selection(&self) -> Option<OutputSelection> {
        match self {
            Self::Artifact
            | Self::Bytecode
            | Self::DeployedBytecode
            | Self::StandardJson
            | Self::Libraries
            | Self::Linearization => None,
            _ => {
                let selection: ContractOutputSelection = (*self).try_into().ok()?;
                Some(OutputSelection::common_output_selection([selection.to_string()]))
            }
        }
    }
}

fn print_json(obj: &impl serde::Serialize) -> Result<()> {
    sh_println!("{}", serde_json::to_string_pretty(obj)?)?;
    Ok(())
}

fn print_json_str(obj: &impl serde::Serialize, key: Option<&str>) -> Result<()> {
    let value = serde_json::to_value(obj)?;
    let value = key.and_then(|k| value.get(k)).unwrap_or(&value);
    if shell::is_json() {
        sh_println!("{}", serde_json::to_string_pretty(value)?)?;
    } else {
        let s = match value.as_str() {
            Some(s) => s.to_string(),
            None => format!("{value:#}"),
        };
        sh_println!("{s}")?;
    }
    Ok(())
}

fn print_yul(yul: Option<&str>, strip_comments: bool) -> Result<()> {
    let Some(yul) = yul else {
        return Err(missing_error("IR output"));
    };

    static YUL_COMMENTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(///.*\n\s*)|(\s*/\*\*.*?\*/)").unwrap());

    let out = if strip_comments {
        YUL_COMMENTS.replace_all(yul, "").into_owned()
    } else {
        yul.to_string()
    };

    if shell::is_json() {
        sh_println!("{}", serde_json::to_string(&out)?)?;
    } else {
        sh_println!("{out}")?;
    }

    Ok(())
}

fn is_solidity_source(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("sol"))
}

fn missing_error(field: &str) -> eyre::Error {
    eyre!(
        "{field} missing from artifact; \
         this could be a spurious caching issue, consider running `forge clean`"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_output_selection() {
        for &field in ContractArtifactField::ALL {
            if field == ContractArtifactField::Artifact {
                let selection: Result<ContractOutputSelection, _> = field.try_into();
                assert!(
                    selection
                        .unwrap_err()
                        .to_string()
                        .eq("Artifact is not supported for ContractOutputSelection")
                );
            } else if field == ContractArtifactField::StandardJson {
                let selection: Result<ContractOutputSelection, _> = field.try_into();
                assert!(
                    selection
                        .unwrap_err()
                        .to_string()
                        .eq("StandardJson is not supported for ContractOutputSelection")
                );
            } else if field == ContractArtifactField::Libraries {
                let selection: Result<ContractOutputSelection, _> = field.try_into();
                assert!(
                    selection
                        .unwrap_err()
                        .to_string()
                        .eq("Libraries is not supported for ContractOutputSelection")
                );
            } else if field == ContractArtifactField::Linearization {
                let selection: Result<ContractOutputSelection, _> = field.try_into();
                assert!(
                    selection
                        .unwrap_err()
                        .to_string()
                        .eq("Linearization is not supported for ContractOutputSelection")
                );
            } else {
                let selection: ContractOutputSelection = field.try_into().unwrap();
                assert_eq!(field, selection);

                let s = field.as_str();
                assert_eq!(s, field.to_string());
                assert_eq!(s.parse::<ContractArtifactField>().unwrap(), field);
                for alias in field.aliases() {
                    assert_eq!(alias.parse::<ContractArtifactField>().unwrap(), field);
                }
            }
        }
    }
}
