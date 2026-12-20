//! project tests

use alloy_primitives::{Address, Bytes};
use foundry_compilers::{
    Artifact, ArtifactFile, ArtifactOutput, ConfigurableArtifacts, ExtraOutputFiles,
    ExtraOutputValues, Graph, Project, ProjectBuilder, ProjectCompileOutput, ProjectPathsConfig,
    RestrictionsWithVersion, SVM_BUILD, TestFileFilter, Updates, apply_updates,
    buildinfo::{BuildInfo, SourceEdit},
    cache::{CompilerCache, SOLIDITY_FILES_CACHE_FILENAME},
    compilers::{
        Compiler, CompilerInput, CompilerOutput,
        multi::{MultiCompiler, MultiCompilerLanguage, MultiCompilerSettings},
        solc::{Solc, SolcCompiler, SolcLanguage, SolcVersionedInput},
        vyper::{Vyper, VyperLanguage, VyperSettings},
    },
    flatten::Flattener,
    info::ContractInfo,
    multi::{MultiCompilerInput, MultiCompilerParser, MultiCompilerRestrictions},
    output::sources::VersionedSourceFile,
    project::{NativeDependencyState, Preprocessor, PreprocessorState, ProjectCompiler},
    project_util::*,
    solc::{Restriction, SolcRestrictions, SolcSettings},
    take_solc_installer_lock,
};
use foundry_compilers_artifacts::{
    BytecodeHash, CompactContractBytecode, Contract, DevDoc, Error, ErrorDoc, EventDoc, EvmVersion,
    FunctionDebugData, Libraries, MethodDoc, ModelCheckerEngine::CHC, ModelCheckerSettings,
    Settings, Severity, SolarSettings, SolcInput, Source, SourceFile, Sources, UserDoc,
    UserDocNotice, output_selection::OutputSelection, remappings::Remapping,
};
use foundry_compilers_core::{
    error::{Result, SolcError},
    utils::{self, RuntimeOrHandle, canonicalize},
};
use semver::{BuildMetadata, Version};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env, fs, io,
    path::{MAIN_SEPARATOR, Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use svm::{Platform, platform};

pub static VYPER: LazyLock<Vyper> = LazyLock::new(|| {
    RuntimeOrHandle::new().block_on(async {
        #[cfg(target_family = "unix")]
        use std::fs::Permissions;

        if let Ok(vyper) = Vyper::new("vyper") {
            return vyper;
        }

        take_solc_installer_lock!(_lock);
        let path = std::env::temp_dir().join("vyper");

        if path.exists() {
            return Vyper::new(&path).unwrap();
        }

        let base = "https://github.com/vyperlang/vyper/releases/download/v0.4.3/vyper.0.4.3+commit.bff19ea2";
        let url = format!(
            "{base}.{}",
            match platform() {
                Platform::MacOsAarch64 => "darwin",
                Platform::LinuxAmd64 => "linux",
                Platform::WindowsAmd64 => "windows.exe",
                platform => panic!("unsupported platform: {platform:?}"),
            }
        );

        let mut retry = 3;
        let mut res = None;
        while retry > 0 {
            match reqwest::get(&url).await.unwrap().error_for_status() {
                Ok(res2) => {
                    res = Some(res2);
                    break;
                }
                Err(e) => {
                    eprintln!("{e}");
                    retry -= 1;
                }
            }
        }
        let res = res.expect("failed to get vyper binary");

        let bytes = res.bytes().await.unwrap();

        std::fs::write(&path, bytes).unwrap();

        #[cfg(target_family = "unix")]
        std::fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();

        Vyper::new(&path).unwrap()
    })
});

#[test]
fn can_get_versioned_linkrefs() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/test-versioned-linkrefs");
    let paths = ProjectPathsConfig::builder()
        .sources(root.join("src"))
        .lib(root.join("lib"))
        .build()
        .unwrap();

    let project = Project::builder()
        .paths(paths)
        .ephemeral()
        .no_artifacts()
        .build(Default::default())
        .unwrap();
    project.compile().unwrap().assert_success();
}

#[test]
fn can_compile_hardhat_sample() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/hardhat-sample");
    let paths = ProjectPathsConfig::builder()
        .sources(root.join("contracts"))
        .lib(root.join("node_modules"));
    let project = TempProject::<SolcCompiler, ConfigurableArtifacts>::new(paths).unwrap();

    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Greeter").is_some());
    assert!(compiled.find_first("console").is_some());
    compiled.assert_success();

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Greeter").is_some());
    assert!(compiled.find_first("console").is_some());
    assert!(compiled.is_unchanged());

    // delete artifacts
    std::fs::remove_dir_all(&project.paths().artifacts).unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Greeter").is_some());
    assert!(compiled.find_first("console").is_some());
    assert!(!compiled.is_unchanged());
}

#[test]
fn abi_cache_reuses_normal_and_missing_artifacts() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::default_output_selection();
    });
    project.add_source("Built", "pragma solidity ^0.8.0; contract Built {}").unwrap();
    let normal_output = project.compile().unwrap();
    normal_output.assert_success();
    let normal_cache = fs::read(project.cache_path()).unwrap();
    let normal_artifacts = project.artifacts_snapshot().unwrap();
    let mut abi_project = project.project().clone();
    abi_project.update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });

    let output = ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached().unwrap();
    output.assert_success();
    assert!(output.is_unchanged());
    assert_eq!(fs::read(project.cache_path()).unwrap(), normal_cache);
    assert!(!project.paths().cache.with_file_name("solidity-files-cache.json.abi").exists());

    project
        .add_source(
            "Discovered",
            "pragma solidity ^0.8.0; import './Built.sol'; contract Discovered is Built {}",
        )
        .unwrap();
    let output = ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached().unwrap();
    output.assert_success();
    assert!(output.find_first("Built").is_some());
    assert!(output.find_first("Discovered").is_some());
    for (id, context) in normal_output.builds() {
        assert_eq!(output.builds().find(|(build, _)| *build == id).unwrap().1, context);
        assert!(context.source_id_to_path.values().all(|path| path.is_absolute()));
    }
    assert_eq!(fs::read(project.cache_path()).unwrap(), normal_cache);
    assert_eq!(project.artifacts_snapshot().unwrap().artifacts, normal_artifacts.artifacts);

    let output = ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached().unwrap();
    output.assert_success();
    assert!(output.is_unchanged());
    assert!(output.find_first("Built").is_some());
    assert!(output.find_first("Discovered").is_some());
    assert_eq!(output.graph().files().count(), 2);
    assert_eq!(fs::read(project.cache_path()).unwrap(), normal_cache);

    let abi_cache = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
    let directory = abi_cache.join("default");
    let generation = directory.join(fs::read_to_string(directory.join("current")).unwrap());
    assert!(!generation.join("artifacts/Built.sol").exists());
    let retired = output.artifact_ids().find(|(id, _)| id.name == "Discovered").unwrap().0.build_id;
    for relative in [
        PathBuf::from("artifacts/Discovered.sol/Discovered.json"),
        PathBuf::from("build-info").join(format!("{retired}.json")),
        PathBuf::from("cache.json"),
    ] {
        let generation = directory.join(fs::read_to_string(directory.join("current")).unwrap());
        fs::write(generation.join(relative), "invalid json").unwrap();
        let output = ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached().unwrap();
        output.assert_success();
        assert!(!output.is_unchanged());
        assert!(output.find_first("Discovered").unwrap().abi.is_some());
        assert_eq!(fs::read(project.cache_path()).unwrap(), normal_cache);
    }
    let mut read_only = abi_project.clone();
    read_only.no_artifacts = true;
    let generation = directory.join(fs::read_to_string(directory.join("current")).unwrap());
    let manifest = fs::read(generation.join("cache.json")).unwrap();
    let output = ProjectCompiler::new(&read_only).unwrap().compile_abi_cached().unwrap();
    output.assert_success();
    assert!(output.is_unchanged());
    assert_eq!(fs::read(generation.join("cache.json")).unwrap(), manifest);
    let sentinel = project.paths().build_infos.join(format!("{retired}.json"));
    fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
    fs::write(&sentinel, "primary sentinel").unwrap();
    project
        .add_source(
            "Built",
            "pragma solidity ^0.8.0; contract Built { function added() public {} }",
        )
        .unwrap();
    let output = ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached().unwrap();
    output.assert_success();
    assert!(!output.is_unchanged());
    assert!(
        output
            .find_first("Discovered")
            .unwrap()
            .abi
            .as_ref()
            .unwrap()
            .functions
            .contains_key("added")
    );
    assert_eq!(fs::read(project.cache_path()).unwrap(), normal_cache);

    let generation = directory.join(fs::read_to_string(directory.join("current")).unwrap());
    assert!(!generation.join("build-info").join(format!("{retired}.json")).exists());
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "primary sentinel");
    fs::remove_file(sentinel).unwrap();
    let output = project.compile().unwrap();
    output.assert_success();
    assert!(!output.is_unchanged());
    assert!(output.find_first("Discovered").unwrap().get_bytecode_bytes().is_some());
    fs::remove_file(project.cache_path()).unwrap();
    project.project().cleanup().unwrap();
    assert!(!abi_cache.exists());
}

#[test]
fn abi_cache_no_compile_writes_nothing() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("Built", "pragma solidity ^0.8.0; contract Built {}").unwrap();
    project.compile().unwrap().assert_success();
    let mut abi_project = project.project().clone();
    abi_project.update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    abi_project.no_compile = true;
    project.add_source("Stale", "pragma solidity ^0.8.0; contract Stale {}").unwrap();
    let compile = || ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached();
    let abi_cache = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
    let lock = abi_cache.with_extension("abi.lock");

    // A stale request creates neither the lock nor the ABI cache.
    assert!(matches!(compile(), Err(SolcError::StaleSources(_))));
    assert!(!lock.exists());
    assert!(!abi_cache.exists());

    // With an existing lock, it stages no ABI cache context.
    fs::write(&lock, "").unwrap();
    assert!(matches!(compile(), Err(SolcError::StaleSources(_))));
    assert!(!abi_cache.exists());
}

#[test]
fn abi_cache_no_compile_shares_lock() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("Built", "pragma solidity ^0.8.0; contract Built {}").unwrap();
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["evm.bytecode".to_string()]);
    });
    project.compile().unwrap().assert_success();
    let mut abi_project = project.project().clone();
    abi_project.update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached().unwrap().assert_success();

    // A concurrent reader holding the lock does not turn a cached ABI into `StaleSources`.
    abi_project.no_compile = true;
    let lock = project.paths().cache.with_file_name("solidity-files-cache.json.abi.lock");
    let reader = fs::File::open(lock).unwrap();
    reader.lock_shared().unwrap();
    let output = ProjectCompiler::new(&abi_project).unwrap().compile_abi_cached().unwrap();
    output.assert_success();
    assert!(output.find_first("Built").unwrap().abi.is_some());
}

#[test]
fn abi_cache_rejects_normal_artifacts_without_abi() {
    for named in [false, true] {
        let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.set_solc("0.8.30");
        let source = project
            .add_source(
                "Contract",
                "pragma solidity ^0.8.0; contract Contract { function foo() public {} }",
            )
            .unwrap();
        project.project_mut().update_output_selection(|selection| {
            *selection = OutputSelection::common_output_selection(["evm.bytecode".to_string()]);
        });
        if named {
            let mut settings = project.project().settings.clone();
            settings.solc.optimizer.enabled = Some(true);
            settings.solc.optimizer.runs = Some(10000);
            project.project_mut().additional_settings.insert("optimized".to_string(), settings);
            project.project_mut().restrictions.insert(
                source,
                RestrictionsWithVersion {
                    restrictions: MultiCompilerRestrictions {
                        solc: SolcRestrictions {
                            optimizer_runs: Restriction { min: Some(10000), ..Default::default() },
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    version: None,
                    compiler: None,
                },
            );
        }
        let normal = project.compile().unwrap();
        normal.assert_success();
        assert!(normal.find_first("Contract").unwrap().abi.is_none());
        let normal_cache = fs::read(project.cache_path()).unwrap();
        let normal_artifacts = project.artifacts_snapshot().unwrap();
        project.project_mut().update_output_selection(|selection| {
            *selection = OutputSelection::common_output_selection(["abi".to_string()]);
        });
        for cached in [false, true] {
            let output =
                ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap();
            output.assert_success();
            assert_eq!(output.is_unchanged(), cached);
            assert_eq!(output.artifact_ids().count(), 1);
            assert!(
                output
                    .find_first("Contract")
                    .unwrap()
                    .abi
                    .as_ref()
                    .unwrap()
                    .functions
                    .contains_key("foo")
            );
            assert_eq!(fs::read(project.cache_path()).unwrap(), normal_cache);
            assert_eq!(project.artifacts_snapshot().unwrap().artifacts, normal_artifacts.artifacts);
        }

        if named {
            project.project_mut().additional_settings.clear();
            project.project_mut().restrictions.clear();
            let output =
                ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap();
            output.assert_success();
            assert_eq!(output.artifact_ids().count(), 1);
            assert_eq!(output.artifact_ids().next().unwrap().0.profile, "default");
            assert!(output.find_first("Contract").unwrap().abi.is_some());
            assert_eq!(fs::read(project.cache_path()).unwrap(), normal_cache);
        }
    }
}

#[test]
fn abi_cache_preserves_preprocessor_input_on_partial_miss() {
    #[derive(Debug)]
    struct SourceAwarePreprocessor(bool);

    impl Preprocessor<MultiCompiler> for SourceAwarePreprocessor {
        fn preprocess(
            &self,
            _compiler: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            mocks: &mut HashSet<PathBuf>,
        ) -> foundry_compilers::error::Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            assert!(input.input.sources.contains_key(Path::new("src/First.sol")));
            if self.0 {
                assert!(input.input.sources.contains_key(Path::new("src/Second.sol")));
            }
            if input.input.sources.contains_key(Path::new("src/Second.sol")) {
                let source = input.input.sources.get_mut(Path::new("src/First.sol")).unwrap();
                source.content =
                    source.content.replace("contract First", "contract Renamed").into();
            }
            mocks.insert(paths.root.join("src/First.sol"));
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("First", "pragma solidity ^0.8.0; contract First { function foo() public pure returns(uint) { return 1; } }").unwrap();
    project.add_source("Second", "pragma solidity ^0.8.0; contract Second {}").unwrap();
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    let first = project.paths().sources.join("First.sol");
    let output =
        ProjectCompiler::with_sources(project.project(), Source::read_all([first]).unwrap())
            .unwrap()
            .with_preprocessor(SourceAwarePreprocessor(false))
            .compile_abi_cached()
            .unwrap();
    output.assert_success();
    assert!(output.find_first("First").is_some());
    for changed in [false, true] {
        if changed {
            project.add_source("First", "pragma solidity ^0.8.0; contract First { function foo() public pure returns(uint) { return 2; } }").unwrap();
        }
        for cached in [false, true] {
            let output = ProjectCompiler::new(project.project())
                .unwrap()
                .with_preprocessor(SourceAwarePreprocessor(true))
                .compile_abi_cached()
                .unwrap();
            output.assert_success();
            assert_eq!(output.is_unchanged(), cached);
            assert_eq!(output.artifact_ids().count(), 2);
            assert!(output.find_first("First").is_none());
            assert!(output.find_first("Renamed").is_some());
        }
    }
    let first = project.paths().sources.join("First.sol");
    let output =
        ProjectCompiler::with_sources(project.project(), Source::read_all([first]).unwrap())
            .unwrap()
            .with_preprocessor(SourceAwarePreprocessor(false))
            .compile_abi_cached()
            .unwrap();
    output.assert_success();
    assert!(output.find_first("First").is_some());
    assert!(output.find_first("Renamed").is_none());
}

#[test]
fn abi_cache_preserves_out_of_scope_mocks() {
    #[derive(Debug)]
    struct MockPreprocessor;

    impl Preprocessor<MultiCompiler> for MockPreprocessor {
        fn preprocess(
            &self,
            _compiler: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            mocks: &mut HashSet<PathBuf>,
        ) -> foundry_compilers::error::Result<()> {
            if let MultiCompilerInput::Solc(input) = input
                && input.input.sources.contains_key(Path::new("test/Mock.sol"))
            {
                mocks.insert(paths.root.join("test/Mock.sol"));
            }
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::default_output_selection();
    });
    let base = project.add_source("Base", "pragma solidity ^0.8.0; contract Base { function foo() public pure returns(uint) { return 1; } }").unwrap();
    let mock = project
        .add_test(
            "Mock",
            "pragma solidity ^0.8.0; import '../src/Base.sol'; contract Mock is Base {}",
        )
        .unwrap();
    let importer = project
        .add_test(
            "Importer",
            "pragma solidity ^0.8.0; import './Mock.sol'; contract Importer is Mock {}",
        )
        .unwrap();
    let mut abi_project = project.project().clone();
    abi_project.update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    let output =
        ProjectCompiler::with_sources(&abi_project, Source::read_all([&importer]).unwrap())
            .unwrap()
            .with_preprocessor(MockPreprocessor)
            .compile_abi_cached()
            .unwrap();
    output.assert_success();
    let cache_path = output
        .compiled_artifacts()
        .artifact_files()
        .find(|artifact| artifact.file.ends_with("Mock.sol/Mock.json"))
        .unwrap()
        .file
        .ancestors()
        .nth(3)
        .unwrap()
        .join("cache.json");

    let unrelated =
        project.add_test("Unrelated", "pragma solidity ^0.8.0; contract Unrelated {}").unwrap();
    ProjectCompiler::with_sources(&abi_project, Source::read_all([unrelated]).unwrap())
        .unwrap()
        .with_preprocessor(MockPreprocessor)
        .compile_abi_cached()
        .unwrap()
        .assert_success();
    let mut cache = CompilerCache::<MultiCompilerSettings>::read(&cache_path).unwrap();
    cache.join_entries(project.root());
    assert!(cache.mocks.contains(&mock));

    project.add_source("Base", "pragma solidity ^0.8.0; contract Base { function foo() public pure returns(uint) { return 2; } }").unwrap();
    ProjectCompiler::with_sources(project.project(), Source::read_all([base]).unwrap())
        .unwrap()
        .with_preprocessor(MockPreprocessor)
        .compile()
        .unwrap()
        .assert_success();
    let output = ProjectCompiler::with_sources(&abi_project, Source::read_all([importer]).unwrap())
        .unwrap()
        .with_preprocessor(MockPreprocessor)
        .compile_abi_cached()
        .unwrap();
    output.assert_success();
    assert!(!output.is_unchanged());
    assert!(
        output
            .compiled_artifacts()
            .artifact_files()
            .any(|artifact| artifact.file.ends_with("Importer.sol/Importer.json"))
    );
}

#[test]
fn abi_cache_preserves_cached_profiles_during_partial_compilation() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    let mut optimized = project.project().settings.clone();
    optimized.solc.optimizer.enabled = Some(true);
    optimized.solc.optimizer.runs = Some(10000);
    project.project_mut().additional_settings.insert("optimized".to_string(), optimized);
    project.add_source("Common", "pragma solidity ^0.8.0; contract Common {}").unwrap();
    let simple = project
        .add_source(
            "Simple",
            "pragma solidity ^0.8.0; import './Common.sol'; contract Simple is Common {}",
        )
        .unwrap();
    let optimized = project
        .add_source(
            "Optimized",
            "pragma solidity ^0.8.0; import './Common.sol'; contract Optimized is Common {}",
        )
        .unwrap();
    project.project_mut().restrictions.insert(
        optimized.clone(),
        RestrictionsWithVersion {
            restrictions: MultiCompilerRestrictions {
                solc: SolcRestrictions {
                    optimizer_runs: Restriction { min: Some(10000), ..Default::default() },
                    ..Default::default()
                },
                ..Default::default()
            },
            version: None,
            compiler: None,
        },
    );
    ProjectCompiler::with_sources(project.project(), Source::read_all([&simple]).unwrap())
        .unwrap()
        .compile_abi_cached()
        .unwrap()
        .assert_success();
    let mut previous = None;
    let mut default_build = None;
    for runs in [10000, 20000] {
        project
            .project_mut()
            .additional_settings
            .get_mut("optimized")
            .unwrap()
            .solc
            .optimizer
            .runs = Some(runs);
        for cached in [false, true] {
            let output = ProjectCompiler::with_sources(
                project.project(),
                Source::read_all([&simple, &optimized]).unwrap(),
            )
            .unwrap()
            .compile_abi_cached()
            .unwrap();
            output.assert_success();
            assert_eq!(output.is_unchanged(), cached);
            let build = output
                .artifact_ids()
                .find(|(id, _)| id.name == "Common" && id.profile == "default")
                .unwrap()
                .0
                .build_id;
            if let Some(default_build) = &default_build {
                assert_eq!(&build, default_build);
            } else {
                default_build = Some(build);
            }
            let ids = output
                .artifact_ids()
                .map(|(id, _)| (id.source, id.name, id.version, id.profile))
                .collect::<BTreeSet<_>>();
            assert_eq!(ids.len(), 4);
            if let Some(previous) = &previous {
                assert_eq!(&ids, previous);
            }
            previous = Some(ids);
        }
    }
}

#[test]
fn preprocessor_state_replaces_only_compiled_profile() {
    #[derive(Debug)]
    struct ClassifyCommon(bool);

    impl Preprocessor<MultiCompiler> for ClassifyCommon {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            if input.input.sources.contains_key(Path::new("src/Common.sol")) {
                state.update(
                    paths.root.join("src/Common.sol"),
                    self.0.then_some(NativeDependencyState::Conservative),
                );
            }
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    let mut optimized = project.project().settings.clone();
    optimized.solc.optimizer.enabled = Some(true);
    optimized.solc.optimizer.runs = Some(10000);
    project.project_mut().additional_settings.insert("optimized".to_string(), optimized);
    project.add_source("Common", "pragma solidity ^0.8.0; contract Common {}").unwrap();
    project
        .add_source(
            "Default",
            "pragma solidity ^0.8.0; import './Common.sol'; contract Default is Common {}",
        )
        .unwrap();
    let optimized = project
        .add_source(
            "Optimized",
            "pragma solidity ^0.8.0; import './Common.sol'; contract Optimized is Common {}",
        )
        .unwrap();
    project.project_mut().restrictions.insert(
        optimized.clone(),
        RestrictionsWithVersion {
            restrictions: MultiCompilerRestrictions {
                solc: SolcRestrictions {
                    optimizer_runs: Restriction { min: Some(10000), ..Default::default() },
                    ..Default::default()
                },
                ..Default::default()
            },
            version: None,
            compiler: None,
        },
    );

    let compile = || {
        ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(ClassifyCommon(true))
            .compile()
            .unwrap()
    };
    let output = compile();
    output.assert_success();

    // A partial rebuild must preserve the suffix that distinguishes the two test suites.
    let optimized_path =
        output.artifact_ids().find(|(id, _)| id.name == "Common.optimized").unwrap().0.path;
    fs::write(&optimized_path, "{}").unwrap();
    let rebuilt = compile();
    rebuilt.assert_success();
    assert!(rebuilt.compiled_artifacts().has_artifact(&optimized_path));

    // Regenerate only the optimized context while the default artifacts remain cached.
    let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    for file in [Path::new("src/Common.sol"), Path::new("src/Optimized.sol")] {
        for (_, profile, artifact) in cache.files[file].artifacts_versions() {
            if profile == "optimized" {
                fs::remove_file(project.artifacts_path().join(&artifact.path)).unwrap();
            }
        }
    }
    ProjectCompiler::with_sources(project.project(), Source::read_all([optimized]).unwrap())
        .unwrap()
        .with_preprocessor(ClassifyCommon(false))
        .compile()
        .unwrap()
        .assert_success();

    let mut cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    cache.join_entries(project.root());
    assert_eq!(
        cache
            .native_dependencies
            .get(&project.paths().sources.join("Common.sol"))
            .and_then(|versions| versions.get(&Version::new(0, 8, 30)))
            .and_then(|profiles| profiles.get("default")),
        Some(&NativeDependencyState::Conservative)
    );
    assert!(
        cache
            .native_dependencies
            .get(&project.paths().sources.join("Common.sol"))
            .and_then(|versions| versions.get(&Version::new(0, 8, 30)))
            .is_some_and(|profiles| !profiles.contains_key("optimized"))
    );
}

#[test]
fn retired_profile_drops_native_dependency_context() {
    #[derive(Debug)]
    struct ClassifyTarget(bool);

    impl Preprocessor<MultiCompiler> for ClassifyTarget {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            if input.input.sources.contains_key(Path::new("src/Target.sol")) {
                state.update(
                    paths.root.join("src/Target.sol"),
                    self.0.then_some(NativeDependencyState::Conservative),
                );
            }
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    let mut optimized = project.project().settings.clone();
    optimized.solc.optimizer.enabled = Some(true);
    optimized.solc.optimizer.runs = Some(10000);
    project.project_mut().additional_settings.insert("optimized".to_owned(), optimized);
    let target =
        project.add_source("Target", "pragma solidity ^0.8.0; contract Target {}").unwrap();
    project.project_mut().restrictions.insert(
        target,
        RestrictionsWithVersion {
            restrictions: MultiCompilerRestrictions {
                solc: SolcRestrictions {
                    optimizer_runs: Restriction { min: Some(10000), ..Default::default() },
                    ..Default::default()
                },
                ..Default::default()
            },
            version: None,
            compiler: None,
        },
    );

    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ClassifyTarget(true))
        .compile()
        .unwrap()
        .assert_success();

    project.project_mut().additional_settings.clear();
    project.project_mut().restrictions.clear();
    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ClassifyTarget(false))
        .compile()
        .unwrap()
        .assert_success();

    let mut cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    cache.join_entries(project.root());
    assert!(!cache.native_dependencies.contains_key(&project.paths().sources.join("Target.sol")));
}

#[test]
fn retired_compiler_version_drops_native_dependency_context() {
    #[derive(Debug)]
    struct ClassifyConsumer(bool);

    impl Preprocessor<MultiCompiler> for ClassifyConsumer {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            state.update(
                paths.root.join("test/Consumer.sol"),
                self.0.then_some(NativeDependencyState::Conservative),
            );
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.29");
    let unrelated = project
        .add_source("Unrelated", "pragma solidity ^0.8.0; contract Unrelated { uint value = 1; }")
        .unwrap();
    let consumer =
        project.add_test("Consumer", "pragma solidity ^0.8.29; contract Consumer {}").unwrap();
    let caller = project
        .add_test(
            "Caller",
            "pragma solidity ^0.8.29; import './Consumer.sol'; contract Caller is Consumer {}",
        )
        .unwrap();
    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ClassifyConsumer(true))
        .compile()
        .unwrap()
        .assert_success();
    let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    assert!(
        cache.native_dependencies[Path::new("test/Consumer.sol")]
            .contains_key(&Version::new(0, 8, 29))
    );

    // Retire every artifact that could have embedded the old observation.
    project.set_solc("0.8.30");
    for file in [&consumer, &caller] {
        fs::write(file, fs::read_to_string(file).unwrap().replace("^0.8.29", "^0.8.30")).unwrap();
    }
    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ClassifyConsumer(false))
        .compile()
        .unwrap()
        .assert_success();
    let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    assert!(cache.native_dependencies.is_empty());

    fs::write(unrelated, "pragma solidity ^0.8.0; contract Unrelated { uint value = 2; }").unwrap();
    let output = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ClassifyConsumer(false))
        .compile()
        .unwrap();
    output.assert_success();
    assert!(!output.is_unchanged());
    assert!(output.compiled_artifacts().artifact_files().all(|artifact| {
        !artifact.file.ends_with("Consumer.sol/Consumer.json")
            && !artifact.file.ends_with("Caller.sol/Caller.json")
    }));
}

#[test]
fn regenerated_source_preserves_dependency_for_surviving_importer() {
    #[derive(Debug)]
    struct PreprocessConsumer(bool);

    impl Preprocessor<MultiCompiler> for PreprocessConsumer {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            if let MultiCompilerInput::Solc(input) = input
                && let Some(consumer) = input.input.sources.get_mut(Path::new("test/Consumer.sol"))
            {
                state.update(
                    paths.root.join("test/Consumer.sol"),
                    self.0.then(|| {
                        NativeDependencyState::Known(BTreeSet::from([paths
                            .root
                            .join("src/Dep.sol")]))
                    }),
                );
                if !self.0 {
                    // Model a later job whose preprocessing removes the native deployment.
                    consumer.content = consumer.content.replace("new Dep().value()", "42").into();
                }
            }
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    let dep = project.add_source("Dep", "pragma solidity ^0.8.0; contract Dep { function value() public pure returns (uint) { return 1; } }").unwrap();
    let consumer = project.add_test("Consumer", "pragma solidity ^0.8.0; import '../src/Dep.sol'; contract Consumer { function value() public returns (uint) { return new Dep().value(); } }").unwrap();
    project.add_test("Caller", "pragma solidity ^0.8.0; import './Consumer.sol'; contract Caller { function value() public returns (uint) { return new Consumer().value(); } }").unwrap();
    let initial = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(PreprocessConsumer(true))
        .compile()
        .unwrap();
    initial.assert_success();
    let initial_caller =
        initial.find_first("Caller").unwrap().get_bytecode_bytes().unwrap().into_owned();

    // Only Consumer's missing artifact is regenerated; Caller still embeds the old Consumer.
    fs::remove_file(project.artifacts_path().join("Consumer.sol/Consumer.json")).unwrap();
    let regenerated =
        ProjectCompiler::with_sources(project.project(), Source::read_all([consumer]).unwrap())
            .unwrap()
            .with_preprocessor(PreprocessConsumer(false))
            .compile()
            .unwrap();
    regenerated.assert_success();
    assert!(
        regenerated
            .compiled_artifacts()
            .artifact_files()
            .any(|artifact| artifact.file.ends_with("Consumer.sol/Consumer.json"))
    );
    assert!(
        regenerated
            .compiled_artifacts()
            .artifact_files()
            .all(|artifact| !artifact.file.ends_with("Caller.sol/Caller.json"))
    );
    let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    assert_eq!(
        cache.native_dependencies[Path::new("test/Consumer.sol")][&Version::new(0, 8, 30)]["default"],
        NativeDependencyState::Known(BTreeSet::from([PathBuf::from("src/Dep.sol")]))
    );

    fs::write(&dep, fs::read_to_string(&dep).unwrap().replace("return 1", "return 2")).unwrap();
    let incremental = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(PreprocessConsumer(false))
        .compile()
        .unwrap();
    incremental.assert_success();
    assert!(
        incremental
            .compiled_artifacts()
            .artifact_files()
            .any(|artifact| artifact.file.ends_with("Caller.sol/Caller.json"))
    );
    let incremental_caller =
        incremental.find_first("Caller").unwrap().get_bytecode_bytes().unwrap().into_owned();
    assert_ne!(initial_caller, incremental_caller);
    project.project().cleanup().unwrap();
    let clean = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(PreprocessConsumer(false))
        .compile()
        .unwrap();
    clean.assert_success();
    assert_eq!(
        &incremental_caller,
        clean.find_first("Caller").unwrap().get_bytecode_bytes().unwrap().as_ref()
    );
}

#[test]
fn preprocessor_state_preserves_dependency_for_optimized_import() {
    #[derive(Debug)]
    struct ClassifyConsumer(bool);

    impl Preprocessor<MultiCompiler> for ClassifyConsumer {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            if input.input.sources.contains_key(Path::new("src/Consumer.sol")) {
                state.update(
                    paths.root.join("src/Consumer.sol"),
                    self.0.then(|| {
                        NativeDependencyState::Known(BTreeSet::from([paths
                            .root
                            .join("src/Dep.sol")]))
                    }),
                );
            }
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("Dep", "pragma solidity ^0.8.0; contract Dep {}").unwrap();
    project
        .add_source(
            "Consumer",
            "pragma solidity ^0.8.0; import './Dep.sol'; contract Consumer is Dep {}",
        )
        .unwrap();
    let importer = project
        .add_source(
            "Importer",
            "pragma solidity ^0.8.0; import './Consumer.sol'; contract Importer { function consume(Consumer) public {} }",
        )
        .unwrap();

    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ClassifyConsumer(true))
        .compile()
        .unwrap()
        .assert_success();
    let mut cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    cache.join_entries(project.root());
    assert_eq!(
        cache
            .native_dependencies
            .get(&project.paths().sources.join("Consumer.sol"))
            .and_then(|versions| versions.get(&Version::new(0, 8, 30)))
            .and_then(|profiles| profiles.get("default")),
        Some(&NativeDependencyState::Known(BTreeSet::from([project
            .paths()
            .sources
            .join("Dep.sol")]))),
        "initial classification was not cached: {:?}",
        cache.native_dependencies
    );

    fs::write(
        importer,
        "pragma solidity ^0.8.0; import './Consumer.sol'; contract Importer { function consume(Consumer) public {} function changed() public {} }",
    )
    .unwrap();
    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ClassifyConsumer(false))
        .compile()
        .unwrap()
        .assert_success();

    let mut cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    cache.join_entries(project.root());
    assert_eq!(
        cache
            .native_dependencies
            .get(&project.paths().sources.join("Consumer.sol"))
            .and_then(|versions| versions.get(&Version::new(0, 8, 30)))
            .and_then(|profiles| profiles.get("default")),
        Some(&NativeDependencyState::Known(BTreeSet::from([project
            .paths()
            .sources
            .join("Dep.sol")])))
    );
}

#[test]
fn conservative_dependency_recompiles_after_repeated_sparse_edits() {
    #[derive(Debug)]
    struct ConservativeConsumer;

    impl Preprocessor<MultiCompiler> for ConservativeConsumer {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            if input.input.sources.contains_key(Path::new("test/Consumer.sol")) {
                state.update(
                    paths.root.join("test/Consumer.sol"),
                    Some(NativeDependencyState::Conservative),
                );
            }
            Ok(())
        }
    }

    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let dependency = project
        .add_source("Dependency", "pragma solidity ^0.8.0; contract Dependency { uint value = 1; }")
        .unwrap();
    let consumer =
        project.add_test("Consumer", "pragma solidity ^0.8.0; contract Consumer {}").unwrap();

    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ConservativeConsumer)
        .compile()
        .unwrap()
        .assert_success();

    for value in [2, 3] {
        fs::write(
            &dependency,
            format!("pragma solidity ^0.8.0; contract Dependency {{ uint value = {value}; }}"),
        )
        .unwrap();
        let output = ProjectCompiler::with_sources(
            project.project(),
            Source::read_all([&consumer]).unwrap(),
        )
        .unwrap()
        .with_preprocessor(ConservativeConsumer)
        .compile()
        .unwrap();
        output.assert_success();
        assert!(!output.is_unchanged(), "edit {value} was hidden by sparse cache eviction");
        assert!(
            output
                .compiled_artifacts()
                .artifact_files()
                .any(|artifact| { artifact.file.ends_with("Consumer.sol/Consumer.json") })
        );
    }
}

#[test]
fn optimized_import_observations_invalidate_new_consumers() {
    #[derive(Debug)]
    struct ReportDependencies(bool);

    impl Preprocessor<MultiCompiler> for ReportDependencies {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            if self.0 && input.input.sources.contains_key(Path::new("test/Caller.sol")) {
                state.update(
                    paths.root.join("test/Consumer.sol"),
                    Some(NativeDependencyState::Known(BTreeSet::from([paths
                        .root
                        .join("src/Dep.sol")]))),
                );
                state.update(
                    paths.root.join("test/Caller.sol"),
                    Some(NativeDependencyState::Known(BTreeSet::from([paths
                        .root
                        .join("test/Consumer.sol")]))),
                );
            }
            Ok(())
        }
    }

    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let dependency = project
        .add_source("Dep", "pragma solidity ^0.8.0; contract Dep { uint value = 1; }")
        .unwrap();
    project
        .add_test(
            "Consumer",
            "pragma solidity ^0.8.0; import '../src/Dep.sol'; contract Consumer {}",
        )
        .unwrap();
    let caller = project
        .add_test(
            "Caller",
            "pragma solidity ^0.8.0; import './Consumer.sol'; contract Caller is Consumer {}",
        )
        .unwrap();

    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ReportDependencies(false))
        .compile()
        .unwrap()
        .assert_success();
    fs::write(
        &caller,
        "pragma solidity ^0.8.0; import './Consumer.sol'; contract Caller is Consumer { function changed() public {} }",
    )
    .unwrap();
    ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ReportDependencies(true))
        .compile()
        .unwrap()
        .assert_success();

    fs::write(dependency, "pragma solidity ^0.8.0; contract Dep { uint value = 2; }").unwrap();
    let output = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ReportDependencies(false))
        .compile()
        .unwrap();
    output.assert_success();
    assert!(
        output
            .compiled_artifacts()
            .artifact_files()
            .any(|artifact| { artifact.file.ends_with("Caller.sol/Caller.json") })
    );
}

#[test]
fn abi_cache_preserves_filtered_context_after_ir_publication() {
    #[derive(Debug)]
    struct CountingPreprocessor(Arc<AtomicUsize>);

    impl Preprocessor<MultiCompiler> for CountingPreprocessor {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.project_mut().settings.solc.optimizer.enabled = Some(false);
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    let source = project
        .add_source(
            "Contract",
            "pragma solidity ^0.8.0; contract Contract { function value() public pure returns (uint) { return 1; } }",
        )
        .unwrap();
    let test = project
        .add_test(
            "Filtered",
            "pragma solidity ^0.8.0; import '../src/Contract.sol'; contract FilteredTest is Contract {}",
        )
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let compile_filtered = || {
        let output = ProjectCompiler::with_sources(
            project.project(),
            Source::read_all([test.clone()]).unwrap(),
        )
        .unwrap()
        .with_preprocessor(CountingPreprocessor(calls.clone()))
        .compile_abi_cached()
        .unwrap();
        output.assert_success();
        output
    };
    assert!(!compile_filtered().is_unchanged());
    assert!(compile_filtered().is_unchanged());
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let mut output_project = project.project().clone();
    output_project.artifacts.additional_values.ir_optimized = true;
    output_project.artifacts.additional_values.assembly = true;
    for cached in [false, true] {
        for field in ["irOptimized", "evm.assembly"] {
            // Optimized assembly inspection enables the optimizer independently of test settings.
            output_project.settings.solc.optimizer.enabled = Some(field == "evm.assembly");
            output_project.update_output_selection(|selection| {
                *selection = OutputSelection::common_output_selection([
                    "abi".to_string(),
                    field.to_string(),
                ]);
            });
            let output = ProjectCompiler::with_sources(
                &output_project,
                Source::read_all([source.clone()]).unwrap(),
            )
            .unwrap()
            .compile_abi_cached()
            .unwrap();
            output.assert_success();
            assert_eq!(output.is_unchanged(), cached);
            let artifact = output.find_first("Contract").unwrap();
            assert_eq!(artifact.ir_optimized.is_some(), field == "irOptimized");
            assert_eq!(artifact.assembly.is_some(), field == "evm.assembly");
        }
    }

    let filtered = compile_filtered();
    assert_eq!(
        (filtered.is_unchanged(), calls.load(Ordering::Relaxed)),
        (true, 1),
        "publishing native ABI + IR must not evict an unchanged filtered ABI context",
    );

    // Non-output settings changes still retire incompatible contexts for the same outputs.
    let mut changed_settings = project.project().clone();
    changed_settings.settings.solc.optimizer.enabled = Some(true);
    let output =
        ProjectCompiler::with_sources(&changed_settings, Source::read_all([source]).unwrap())
            .unwrap()
            .compile_abi_cached()
            .unwrap();
    output.assert_success();
    assert!(!output.is_unchanged());
    assert!(!compile_filtered().is_unchanged());
    assert!(compile_filtered().is_unchanged());
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[test]
fn abi_cache_separates_artifact_value_settings() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection([
            "abi".to_string(),
            "irOptimized".to_string(),
        ]);
    });
    project.add_source("Contract", "pragma solidity ^0.8.0; contract Contract {}").unwrap();

    for (retain_ir, cached) in [(false, false), (true, false), (false, true), (true, true)] {
        project.project_mut().artifacts.additional_values.ir_optimized = retain_ir;
        let output = ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap();
        output.assert_success();
        assert_eq!(output.is_unchanged(), cached);
        assert_eq!(output.find_first("Contract").unwrap().ir_optimized.is_some(), retain_ir);
    }
}

#[derive(Debug)]
struct Noop;

impl Preprocessor<MultiCompiler> for Noop {
    fn preprocess(
        &self,
        _: &MultiCompiler,
        _: &mut MultiCompilerInput,
        _: &ProjectPathsConfig<MultiCompilerLanguage>,
        _: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        Ok(())
    }
}

#[test]
fn abi_cache_prunes_obsolete_contexts_and_preserves_valid_filters() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    for name in ["First", "Second", "Third"] {
        project.add_source(name, format!("pragma solidity ^0.8.0; contract {name} {{}} ")).unwrap();
    }
    let compile = |name: &str| {
        let output = ProjectCompiler::with_sources(
            project.project(),
            Source::read_all([project.paths().sources.join(format!("{name}.sol"))]).unwrap(),
        )
        .unwrap()
        .with_preprocessor(Noop)
        .compile_abi_cached()
        .unwrap();
        output.assert_success();
        output
    };
    for cached in [false, true] {
        for name in ["First", "Second"] {
            assert_eq!(compile(name).is_unchanged(), cached);
        }
    }
    let root = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    for entry in fs::read_dir(&root).unwrap() {
        let directory = entry.unwrap().path();
        fs::create_dir(directory.join("generation-abandoned")).unwrap();
        fs::write(directory.join(".current-abandoned"), "interrupted publication").unwrap();
    }
    fs::create_dir_all(root.join("abandoned/generation-interrupted")).unwrap();
    let second = project.paths().sources.join("Second.sol");
    fs::write(second, "pragma solidity ^0.8.0; contract Second { function added() public {} }")
        .unwrap();
    assert!(!compile("Third").is_unchanged());
    // The changed Second context is obsolete; First is absent from this graph but still valid.
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    assert!(compile("First").is_unchanged());
    assert!(compile("Third").is_unchanged());
    for entry in fs::read_dir(&root).unwrap() {
        let directory = entry.unwrap().path();
        assert_eq!(fs::read_dir(directory).unwrap().count(), 2);
    }
}

#[test]
fn abi_cache_migrates_legacy_storage_after_successful_publication() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("Built", "pragma solidity ^0.8.0; contract Built {}").unwrap();
    project.compile().unwrap().assert_success();
    let primary = fs::read(project.cache_path()).unwrap();
    project.add_source("Discovered", "pragma solidity ^0.8.0; contract Discovered {}").unwrap();
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    let compile = || {
        ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(Noop)
            .compile_abi_cached()
            .unwrap()
    };
    compile().assert_success();
    let root = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
    let directory = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    let generation = directory.join(fs::read_to_string(directory.join("current")).unwrap());
    // Recreate the baseline layout, whose manifest uses paths relative to artifacts/.
    for name in ["cache.json", "artifacts", "build-info"] {
        fs::rename(generation.join(name), directory.join(name)).unwrap();
    }
    fs::remove_dir(generation).unwrap();
    fs::remove_file(directory.join("current")).unwrap();
    fs::write(root.join("cache.json"), "old unpreprocessed manifest").unwrap();
    fs::create_dir(root.join("artifacts")).unwrap();
    fs::create_dir(root.join("build-info")).unwrap();
    let refreshed = compile();
    refreshed.assert_success();
    assert!(!refreshed.is_unchanged());
    for parent in [&root, &directory] {
        for name in ["cache.json", "artifacts", "build-info"] {
            assert!(!parent.join(name).exists());
        }
    }
    assert!(compile().is_unchanged());
    assert_eq!(fs::read(project.cache_path()).unwrap(), primary);
}

#[test]
fn abi_cache_concurrent_refresh_keeps_snapshots_coherent() {
    #[derive(Debug)]
    struct Paused(std::sync::mpsc::Sender<()>, std::sync::Mutex<std::sync::mpsc::Receiver<()>>);
    impl Preprocessor<MultiCompiler> for Paused {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> foundry_compilers::error::Result<()> {
            self.0.send(()).unwrap();
            self.1.lock().unwrap().recv().unwrap();
            Ok(())
        }
    }
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    project.add_source("Contract", "pragma solidity ^0.8.0; contract Contract {}").unwrap();
    ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap().assert_success();
    let root = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
    let directory = root.join("default");
    let current = fs::read(directory.join("current")).unwrap();
    project
        .add_source(
            "Contract",
            "pragma solidity ^0.8.0; contract Contract { function added() public {} }",
        )
        .unwrap();
    let (staged_tx, staged_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let writer_project = project.project().clone();
    let writer = std::thread::spawn(move || {
        ProjectCompiler::new(&writer_project)
            .unwrap()
            .with_preprocessor(Paused(staged_tx, std::sync::Mutex::new(resume_rx)))
            .compile_abi_cached()
            .unwrap()
    });
    staged_rx.recv().unwrap();
    // While the writer holds the store lock, another caller compiles in memory without
    // observing or modifying staging files. It must not wait for the writer to finish.
    let concurrent = ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap();
    concurrent.assert_success();
    assert!(!concurrent.is_unchanged());
    assert_eq!(fs::read(directory.join("current")).unwrap(), current);
    resume_tx.send(()).unwrap();
    let published = writer.join().unwrap();
    published.assert_success();
    assert_eq!(
        concurrent.find_first("Contract").unwrap().abi,
        published.find_first("Contract").unwrap().abi
    );
    // Publishing the changed dependency also retires the now-invalid default context.
    assert!(!directory.exists());
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn abi_cache_failed_generation_preserves_published_artifacts() {
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        None,
        ArtifactParent,
        BuildInfo,
        Manifest,
        Publication,
    }

    #[derive(Debug)]
    struct FailingStorage(Failure);

    impl Preprocessor<MultiCompiler> for FailingStorage {
        fn preprocess(
            &self,
            _compiler: &MultiCompiler,
            _input: &mut MultiCompilerInput,
            paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _mocks: &mut HashSet<PathBuf>,
        ) -> foundry_compilers::error::Result<()> {
            if matches!(self.0, Failure::None) {
                return Ok(());
            }
            let root = paths.cache.with_file_name("solidity-files-cache.json.abi");
            let directory = fs::read_dir(root).unwrap().next().unwrap().unwrap().path();
            let current = fs::read_to_string(directory.join("current")).unwrap();
            let generation = fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.is_dir() && path.file_name().unwrap() != current.as_str())
                .unwrap();
            let blocked = match self.0 {
                Failure::ArtifactParent => generation.join("artifacts/Contract.sol"),
                Failure::BuildInfo => generation.join("build-info"),
                Failure::Manifest => generation.join("cache.json"),
                Failure::Publication => directory.join("current"),
                Failure::None => unreachable!(),
            };
            if blocked.is_dir() {
                fs::remove_dir_all(&blocked).unwrap();
            } else if blocked.exists() {
                fs::remove_file(&blocked).unwrap();
            }
            if matches!(self.0, Failure::Manifest | Failure::Publication) {
                fs::create_dir_all(&blocked).unwrap();
                fs::write(blocked.join("blocked"), "blocked").unwrap();
            } else {
                fs::create_dir_all(blocked.parent().unwrap()).unwrap();
                fs::write(blocked, "blocked").unwrap();
            }
            Ok(())
        }
    }

    for failure in
        [Failure::ArtifactParent, Failure::BuildInfo, Failure::Manifest, Failure::Publication]
    {
        let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.set_solc("0.8.30");
        project.project_mut().update_output_selection(|selection| {
            *selection = OutputSelection::common_output_selection(["abi".to_string()]);
        });
        let source_a =
            "pragma solidity ^0.8.0; contract Contract { function original() public {} }";
        project.add_source("Contract", source_a).unwrap();
        let original = ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(FailingStorage(Failure::None))
            .compile_abi_cached()
            .unwrap();
        original.assert_success();
        let root = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
        let directory = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        let pointer = fs::read(directory.join("current")).unwrap();
        let generation = directory.join(std::str::from_utf8(&pointer).unwrap());
        let artifact = generation.join("artifacts/Contract.sol/Contract.json");
        let bytes = fs::read(&artifact).unwrap();
        project
            .add_source(
                "Contract",
                "pragma solidity ^0.8.0; contract Contract { function changed() public {} }",
            )
            .unwrap();
        let changed = ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(FailingStorage(failure))
            .compile_abi_cached()
            .unwrap();
        changed.assert_success();
        assert!(
            changed
                .find_first("Contract")
                .unwrap()
                .abi
                .as_ref()
                .unwrap()
                .functions
                .contains_key("changed")
        );
        assert_eq!(fs::read(&artifact).unwrap(), bytes, "{failure:?}");
        if matches!(failure, Failure::Publication) {
            fs::remove_dir_all(directory.join("current")).unwrap();
            fs::write(directory.join("current"), &pointer).unwrap();
        }
        assert_eq!(fs::read(directory.join("current")).unwrap(), pointer);
        project.add_source("Contract", source_a).unwrap();
        let restored = ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(FailingStorage(Failure::None))
            .compile_abi_cached()
            .unwrap();
        restored.assert_success();
        assert!(restored.is_unchanged(), "{failure:?}");
        assert_eq!(
            restored.find_first("Contract").unwrap().abi,
            original.find_first("Contract").unwrap().abi
        );
        assert_eq!(restored.builds().collect::<Vec<_>>(), original.builds().collect::<Vec<_>>());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
    }
}

#[test]
#[cfg(unix)]
fn abi_cache_cleanup_failure_still_cleans_normal_output() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("Contract", "pragma solidity ^0.8.0; contract Contract {}").unwrap();
    project.compile().unwrap().assert_success();
    let abi_cache = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
    fs::create_dir_all(&abi_cache).unwrap();
    let blocked = abi_cache.join("blocked");
    fs::write(&blocked, "cached data").unwrap();
    fs::set_permissions(&abi_cache, fs::Permissions::from_mode(0o500)).unwrap();
    let cleanup = project.project().cleanup();
    // Restore permissions before asserting so the temporary project remains removable.
    if abi_cache.exists() {
        fs::set_permissions(&abi_cache, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Privileged test runners can remove read-only directories.
    if blocked.exists() {
        assert!(cleanup.is_err());
    }
    assert!(!project.cache_path().exists());
    assert!(!project.paths().artifacts.exists());
    assert!(!project.paths().build_infos.exists());
}

#[test]
fn abi_cache_respects_disabled_and_read_only_requests() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("Contract", "pragma solidity ^0.8.0; contract Contract {}").unwrap();
    project.project_mut().update_output_selection(|selection| {
        *selection = OutputSelection::common_output_selection(["abi".to_string()]);
    });
    let abi_cache = project.paths().cache.with_file_name("solidity-files-cache.json.abi");
    project.project_mut().cached = false;
    ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap().assert_success();
    assert!(!abi_cache.exists());
    assert!(fs::read_dir(&project.paths().artifacts).unwrap().next().is_none());

    project.project_mut().cached = true;
    project.project_mut().no_artifacts = true;
    ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap().assert_success();
    assert!(!abi_cache.exists());
    assert!(fs::read_dir(&project.paths().artifacts).unwrap().next().is_none());

    // A non-directory cache namespace makes persistence unavailable on every platform.
    fs::create_dir_all(abi_cache.parent().unwrap()).unwrap();
    fs::write(&abi_cache, "unavailable").unwrap();
    project.project_mut().no_artifacts = false;
    ProjectCompiler::new(project.project()).unwrap().compile_abi_cached().unwrap().assert_success();
    assert_eq!(fs::read_to_string(&abi_cache).unwrap(), "unavailable");
    assert!(fs::read_dir(&project.paths().artifacts).unwrap().next().is_none());
    project.project().cleanup().unwrap();
    assert!(!abi_cache.exists());
}

#[test]
fn can_compile_dapp_sample() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/dapp-sample");
    let paths = ProjectPathsConfig::builder().sources(root.join("src")).lib(root.join("lib"));
    let project = TempProject::<SolcCompiler, ConfigurableArtifacts>::new(paths).unwrap();

    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    compiled.assert_success();

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(compiled.is_unchanged());

    let cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();

    // delete artifacts
    std::fs::remove_dir_all(&project.paths().artifacts).unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(!compiled.is_unchanged());

    let updated_cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();
    assert_eq!(cache, updated_cache);
}

#[test]
fn can_compile_yul_sample() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/yul-sample");
    let paths = ProjectPathsConfig::builder().sources(root);
    let project = TempProject::<SolcCompiler, ConfigurableArtifacts>::new(paths).unwrap();

    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(compiled.find_first("SimpleStore").is_some());
    compiled.assert_success();

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(compiled.find_first("SimpleStore").is_some());
    assert!(compiled.is_unchanged());

    let cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();

    // delete artifacts
    std::fs::remove_dir_all(&project.paths().artifacts).unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(compiled.find_first("SimpleStore").is_some());
    assert!(!compiled.is_unchanged());

    let updated_cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();
    assert_eq!(cache, updated_cache);
}

#[test]
fn can_compile_configured() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/dapp-sample");
    let paths = ProjectPathsConfig::builder().sources(root.join("src")).lib(root.join("lib"));

    let handler = ConfigurableArtifacts {
        additional_values: ExtraOutputValues {
            metadata: true,
            ir: true,
            ir_optimized: true,
            opcodes: true,
            legacy_assembly: true,
            ..Default::default()
        },
        ..Default::default()
    };

    let settings = handler.solc_settings();
    let project = TempProject::with_artifacts(paths, handler).unwrap().with_solc_settings(settings);
    let compiled = project.compile().unwrap();
    let artifact = compiled.find_first("Dapp").unwrap();
    assert!(artifact.metadata.is_some());
    assert!(artifact.raw_metadata.is_some());
    assert!(artifact.ir.is_some());
    assert!(artifact.ir_optimized.is_some());
    assert!(artifact.opcodes.is_some());
    assert!(artifact.opcodes.is_some());
    assert!(artifact.legacy_assembly.is_some());
}

#[test]
fn can_compile_function_debug_data() {
    let handler = ConfigurableArtifacts::new(
        ["evm.bytecode.functionDebugData", "evm.deployedBytecode.functionDebugData"]
            .map(|selection| selection.parse().unwrap()),
        [],
    );
    let settings = handler.solc_settings();
    let mut project = TempProject::<MultiCompiler, ConfigurableArtifacts>::prefixed_with_artifacts(
        "function-debug-data",
        ProjectPathsConfig::builder(),
        handler,
    )
    .unwrap()
    .with_solc_settings(settings);
    project.set_solc("0.8.10");
    project
        .add_source(
            "Foo",
            r"
    pragma solidity ^0.8.10;

    contract Foo {
        constructor() { run(1); }
        function twice(uint256 x) internal pure returns (uint256) { return x * 2; }
        function run(uint256 x) public pure returns (uint256) { return twice(x); }
    }
    ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    let artifact = compiled.find_first("Foo").unwrap();
    let has_twice = |data: &Option<BTreeMap<String, FunctionDebugData>>| {
        data.as_ref().unwrap().values().any(|f| {
            f.parameter_slots == Some(1) && f.return_slots == Some(1) && f.entry_point.is_some()
        })
    };
    assert!(has_twice(&artifact.function_debug_data));
    assert!(has_twice(&artifact.deployed_function_debug_data));
    assert_ne!(artifact.function_debug_data, artifact.deployed_function_debug_data);
}

#[test]
fn can_compile_dapp_detect_changes_in_libs() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let remapping = project.paths().libraries[0].join("remapping");
    project
        .paths_mut()
        .remappings
        .push(Remapping::from_str(&format!("remapping/={}/", remapping.display())).unwrap());

    let src = project
        .add_source(
            "Foo",
            r#"
    pragma solidity ^0.8.10;
    import "remapping/Bar.sol";

    contract Foo {}
   "#,
        )
        .unwrap();

    let lib = project
        .add_lib(
            "remapping/Bar",
            r"
    pragma solidity ^0.8.10;

    contract Bar {}
    ",
        )
        .unwrap();

    let graph = Graph::<MultiCompilerParser>::resolve(project.paths()).unwrap();
    assert_eq!(graph.files().len(), 2);
    assert_eq!(graph.files().clone(), HashMap::from([(src, 0), (lib, 1),]));

    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Foo").is_some());
    assert!(compiled.find_first("Bar").is_some());
    compiled.assert_success();

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Foo").is_some());
    assert!(compiled.is_unchanged());

    let cache = CompilerCache::<SolcSettings>::read(&project.paths().cache).unwrap();
    assert_eq!(cache.files.len(), 2);

    // overwrite lib
    project
        .add_lib(
            "remapping/Bar",
            r"
    pragma solidity ^0.8.10;

    // changed lib
    contract Bar {}
    ",
        )
        .unwrap();

    let graph = Graph::<MultiCompilerParser>::resolve(project.paths()).unwrap();
    assert_eq!(graph.files().len(), 2);

    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Foo").is_some());
    assert!(compiled.find_first("Bar").is_some());
    // ensure change is detected
    assert!(!compiled.is_unchanged());
}

#[test]
fn can_compile_dapp_detect_changes_in_resolved_imports() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let lib = project.paths().libraries[0].clone();
    project
        .paths_mut()
        .remappings
        .push(Remapping::from_str(&format!("@dep/={}/", lib.join("a").display())).unwrap());

    project
        .add_source(
            "UsesDep",
            r#"
    pragma solidity ^0.8.10;
    import {Impl} from "@dep/Impl.sol";

    contract UsesDep { function value() external returns (uint256) { return new Impl().value(); } }
   "#,
        )
        .unwrap();
    project
        .add_source(
            "KeepDeps",
            r#"
    pragma solidity ^0.8.10;
    import {Impl as A} from "../lib/a/Impl.sol";
    import {Impl as B} from "../lib/b/Impl.sol";

    contract KeepDeps { function keep(A, B) external pure {} }
   "#,
        )
        .unwrap();
    project
        .add_lib(
            "a/Impl",
            r#"
    pragma solidity ^0.8.10;
    contract Impl { function value() external pure returns (uint256) { return 1; } }
   "#,
        )
        .unwrap();
    project
        .add_lib(
            "b/Impl",
            r#"
    pragma solidity ^0.8.10;
    contract Impl { function value() external pure returns (uint256) { return 2; } }
   "#,
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert!(project.compile().unwrap().is_unchanged());

    project.paths_mut().remappings[0] =
        Remapping::from_str(&format!("@dep/={}/", lib.join("b").display())).unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());

    let cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();
    assert_eq!(
        cache.files[Path::new("src/UsesDep.sol")].imports,
        BTreeSet::from([PathBuf::from("lib/b/Impl.sol")])
    );
}

#[test]
fn can_compile_dapp_invalidate_changed_cached_imports() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.add_source("Dep", "pragma solidity ^0.8.10; contract Dep {}").unwrap();
    project
        .add_source(
            "UsesDep",
            "pragma solidity ^0.8.10; import './Dep.sol'; contract UsesDep is Dep {}",
        )
        .unwrap();
    project.add_source("Unrelated", "pragma solidity ^0.8.10; contract Unrelated {}").unwrap();
    project.compile().unwrap().assert_success();
    assert!(project.compile().unwrap().is_unchanged());

    let expected = BTreeSet::from([PathBuf::from("src/Dep.sol")]);
    for imports in [
        BTreeSet::new(),
        BTreeSet::from([PathBuf::from("src/Unrelated.sol")]),
        BTreeSet::from([PathBuf::from("src/Dep.sol"), PathBuf::from("src/Unrelated.sol")]),
    ] {
        let mut cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
        let entry = cache.files.get_mut(Path::new("src/UsesDep.sol")).unwrap();
        assert_eq!(entry.imports, expected);
        // Leave source contents, artifacts, settings, and remappings unchanged.
        entry.imports = imports;
        cache.write(project.cache_path()).unwrap();

        let compiled = project.compile().unwrap();
        compiled.assert_success();
        assert!(!compiled.is_unchanged());
        assert!(compiled.compiled_artifacts().find_first("UsesDep").is_some());
        assert!(compiled.compiled_artifacts().find_first("Unrelated").is_none());
        assert!(compiled.cached_artifacts().find_first("Unrelated").is_some());

        let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
        assert_eq!(cache.files[Path::new("src/UsesDep.sol")].imports, expected);
        let unchanged = project.compile().unwrap();
        unchanged.assert_success();
        assert!(unchanged.is_unchanged());
    }
}

#[test]
fn can_compile_dapp_detect_changes_in_file_remapped_imports() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project
        .paths_mut()
        .remappings
        .push(Remapping::from_str("lib/dep/Math.sol=src/Math.sol").unwrap());

    project.add_lib("dep/Math", "pragma solidity ^0.8.10; contract Math {}").unwrap();
    project
        .add_lib("dep/Lib", "pragma solidity ^0.8.10; import './Math.sol'; contract Lib is Math {}")
        .unwrap();
    project
        .add_source(
            "UsesLib",
            "pragma solidity ^0.8.10; import '../lib/dep/Lib.sol'; contract UsesLib is Lib {}",
        )
        .unwrap();
    project.add_source("Math", "pragma solidity ^0.8.10; contract Math {}").unwrap();
    project.compile().unwrap().assert_success();
    assert!(project.compile().unwrap().is_unchanged());

    project.add_source("Math", "pragma solidity ^0.8.10; contract Math { uint256 x; }").unwrap();
    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.compiled_artifacts().find_first("UsesLib").is_some());

    let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    assert_eq!(
        cache.files[Path::new("lib/dep/Lib.sol")].imports,
        BTreeSet::from([PathBuf::from("src/Math.sol")])
    );

    // A change to a remapped import that only exists in memory recompiles its importers.
    project.paths_mut().remappings.push(Remapping::from_str("mem/=lib/mem/").unwrap());
    project
        .add_source(
            "UsesMem",
            "pragma solidity ^0.8.10; import 'mem/Value.sol'; contract UsesMem { function value() external pure returns (uint256) { return VALUE; } }",
        )
        .unwrap();
    let in_memory = project.root().join("lib/mem/Value.sol");
    let compile = |value: u32| {
        let mut sources = project.paths().read_input_files().unwrap();
        sources.insert(
            in_memory.clone(),
            Source::new(format!("pragma solidity ^0.8.10; uint256 constant VALUE = {value};")),
        );
        let output =
            ProjectCompiler::with_sources(project.project(), sources).unwrap().compile().unwrap();
        output.assert_success();
        output
    };
    let before = compile(1);
    let after = compile(2);
    assert!(after.compiled_artifacts().find_first("UsesMem").is_some());
    assert_ne!(
        before.find_first("UsesMem").unwrap().get_deployed_bytecode_bytes().unwrap(),
        after.find_first("UsesMem").unwrap().get_deployed_bytecode_bytes().unwrap()
    );
}

#[test]
fn can_compile_dapp_detect_swapped_remapping_bindings() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let lib = project.paths().libraries[0].clone();
    project.paths_mut().remappings.extend([
        Remapping::from_str(&format!("@first/={}/", lib.join("a").display())).unwrap(),
        Remapping::from_str(&format!("@second/={}/", lib.join("b").display())).unwrap(),
    ]);

    project
        .add_source(
            "UsesDeps",
            r#"
    pragma solidity ^0.8.10;
    import {Impl as First} from "@first/Impl.sol";
    import {Impl as Second} from "@second/Impl.sol";

    contract UsesDeps {
        function first() external returns (uint256) { return new First().value(); }
        function second() external returns (uint256) { return new Second().value(); }
    }
   "#,
        )
        .unwrap();
    project
        .add_lib(
            "a/Impl",
            r#"
    pragma solidity ^0.8.10;
    contract Impl { function value() external pure returns (uint256) { return 1; } }
   "#,
        )
        .unwrap();
    project
        .add_lib(
            "b/Impl",
            r#"
    pragma solidity ^0.8.10;
    contract Impl { function value() external pure returns (uint256) { return 2; } }
   "#,
        )
        .unwrap();

    project.compile().unwrap().assert_success();
    assert!(project.compile().unwrap().is_unchanged());

    project.paths_mut().remappings.swap(0, 1);

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
}

#[test]
fn can_remove_build_infos_of_invalidated_cache() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.project_mut().build_info = true;
    project.add_source("A", "pragma solidity ^0.8.10; contract A {}").unwrap();

    let build_infos = |project: &TempProject<MultiCompiler>| {
        fs::read_dir(project.project().build_info_path())
            .unwrap()
            .map(|entry| entry.unwrap().path().file_stem().unwrap().to_string_lossy().into_owned())
            .collect::<BTreeSet<_>>()
    };

    project.compile().unwrap().assert_success();
    let initial = build_infos(&project);
    assert_eq!(initial.len(), 1);

    // An unused remapping, such as one discovered in a newly installed library, invalidates the
    // cache and changes the compiler input.
    let lib = project.paths().libraries[0].join("dep");
    project
        .paths_mut()
        .remappings
        .push(Remapping::from_str(&format!("@dep/={}/", lib.display())).unwrap());
    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());

    let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    let current = build_infos(&project);
    assert_eq!(current, cache.builds);
    assert_eq!(current.len(), 1);
    assert!(current.is_disjoint(&initial));
}

#[test]
fn can_compile_dapp_detect_changes_in_sources() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let src = project
        .add_source(
            "DssSpell.t",
            r#"
    pragma solidity ^0.8.10;
    import "./DssSpell.t.base.sol";

   contract DssSpellTest is DssSpellTestBase { }
   "#,
        )
        .unwrap();

    let base = project
        .add_source(
            "DssSpell.t.base",
            r"
    pragma solidity ^0.8.10;

  contract DssSpellTestBase {
       address deployed_spell;
       function setUp() public {
           deployed_spell = address(0xA867399B43aF7790aC800f2fF3Fa7387dc52Ec5E);
       }
  }
   ",
        )
        .unwrap();

    let graph = Graph::<MultiCompilerParser>::resolve(project.paths()).unwrap();
    assert_eq!(graph.files().len(), 2);
    assert_eq!(graph.files().clone(), HashMap::from([(base, 0), (src, 1),]));
    assert_eq!(graph.imported_nodes(1).to_vec(), vec![0]);

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("DssSpellTest").is_some());
    assert!(compiled.find_first("DssSpellTestBase").is_some());

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.is_unchanged());
    assert!(compiled.find_first("DssSpellTest").is_some());
    assert!(compiled.find_first("DssSpellTestBase").is_some());

    let cache = CompilerCache::<SolcSettings>::read(&project.paths().cache).unwrap();
    assert_eq!(cache.files.len(), 2);

    let artifacts = compiled.into_artifacts().collect::<HashMap<_, _>>();

    // overwrite import
    let _ = project
        .add_source(
            "DssSpell.t.base",
            r"
    pragma solidity ^0.8.10;

  contract DssSpellTestBase {
       address deployed_spell;
       function setUp() public {
           deployed_spell = address(0);
       }
  }
   ",
        )
        .unwrap();
    let graph = Graph::<MultiCompilerParser>::resolve(project.paths()).unwrap();
    assert_eq!(graph.files().len(), 2);

    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("DssSpellTest").is_some());
    assert!(compiled.find_first("DssSpellTestBase").is_some());
    // ensure change is detected
    assert!(!compiled.is_unchanged());

    // and all recompiled artifacts are different
    for (p, artifact) in compiled.into_artifacts() {
        let other = artifacts
            .iter()
            .find(|(id, _)| id.name == p.name && id.version == p.version && id.source == p.source)
            .unwrap()
            .1;
        assert_ne!(artifact, *other);
    }
}

#[test]
fn can_emit_build_info() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.project_mut().build_info = true;
    project
        .add_source(
            "A",
            r#"
pragma solidity ^0.8.10;
import "./B.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r"
pragma solidity ^0.8.10;
contract B { }
",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let info_dir = project.project().build_info_path();
    assert!(info_dir.exists());

    let mut build_info_count = 0;
    for entry in fs::read_dir(info_dir).unwrap() {
        let _info =
            BuildInfo::<SolcInput, CompilerOutput<Error, Contract>>::read(&entry.unwrap().path())
                .unwrap();
        build_info_count += 1;
    }
    assert_eq!(build_info_count, 1);
}

#[test]
fn can_clean_build_info() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project.project_mut().build_info = true;
    project.project_mut().paths.build_infos = project.project_mut().paths.root.join("build-info");
    project
        .add_source(
            "A",
            r#"
pragma solidity ^0.8.10;
import "./B.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r"
pragma solidity ^0.8.10;
contract B { }
",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let info_dir = project.project().build_info_path();
    assert!(info_dir.exists());

    let mut build_info_count = 0;
    for entry in fs::read_dir(info_dir).unwrap() {
        let _info =
            BuildInfo::<SolcInput, CompilerOutput<Error, Contract>>::read(&entry.unwrap().path())
                .unwrap();
        build_info_count += 1;
    }
    assert_eq!(build_info_count, 1);

    project.project().cleanup().unwrap();

    assert!(!project.project().build_info_path().exists());
}

#[test]
fn can_compile_dapp_sample_with_cache() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path();
    let cache = root.join("cache").join(SOLIDITY_FILES_CACHE_FILENAME);
    let artifacts = root.join("out");

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let orig_root = manifest_dir.join("../../test-data/dapp-sample");
    let cache_testdata_dir = manifest_dir.join("../../test-data/cache-sample/");
    copy_dir_all(&orig_root, tmp_dir.path()).unwrap();
    let paths = ProjectPathsConfig::builder()
        .cache(cache)
        .sources(root.join("src"))
        .artifacts(artifacts)
        .lib(root.join("lib"))
        .root(root)
        .build()
        .unwrap();

    // first compile
    let project = Project::builder().paths(paths).build(Default::default()).unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    compiled.assert_success();

    // cache is used when nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(compiled.is_unchanged());

    // deleted artifacts cause recompile even with cache
    std::fs::remove_dir_all(project.artifacts_path()).unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(!compiled.is_unchanged());

    // new file is compiled even with partial cache
    std::fs::copy(cache_testdata_dir.join("NewContract.sol"), root.join("src/NewContract.sol"))
        .unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_some());
    assert!(compiled.find_first("NewContract").is_some());
    assert!(!compiled.is_unchanged());
    assert_eq!(
        compiled.into_artifacts().map(|(artifact_id, _)| artifact_id.name).collect::<HashSet<_>>(),
        HashSet::from([
            "Dapp".to_string(),
            "DappTest".to_string(),
            "DSTest".to_string(),
            "NewContract".to_string(),
        ])
    );

    // old cached artifact is not taken from the cache
    std::fs::copy(cache_testdata_dir.join("Dapp.sol"), root.join("src/Dapp.sol")).unwrap();
    let compiled = project.compile().unwrap();
    assert_eq!(
        compiled.into_artifacts().map(|(artifact_id, _)| artifact_id.name).collect::<HashSet<_>>(),
        HashSet::from([
            "DappTest".to_string(),
            "NewContract".to_string(),
            "DSTest".to_string(),
            "Dapp".to_string(),
        ])
    );

    // deleted artifact is not taken from the cache
    std::fs::remove_file(project.paths.sources.join("Dapp.sol")).unwrap();
    let compiled: ProjectCompileOutput<_> = project.compile().unwrap();
    assert!(compiled.find_first("Dapp").is_none());
}

#[test]
fn cached_compile_rejects_overwritten_artifact() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    let source = project.add_basic_source("A", "^0.8.0").unwrap();
    project.add_basic_source("B", "^0.8.0").unwrap();
    let original = project.compile().unwrap();
    original.assert_success();

    // An uncached build can overwrite A without updating the original cache.
    let mut uncached = project.project().clone();
    uncached.cached = false;
    uncached.settings.solc.optimizer.enabled = Some(true);
    let optimized = uncached.compile_file(&source).unwrap();
    optimized.assert_success();
    assert_ne!(original.find_first("A"), optimized.find_first("A"));

    let cache = CompilerCache::<MultiCompilerSettings>::read_joined(project.paths()).unwrap();
    assert!(matches!(
        cache.read_artifact::<serde_json::Value>(&source, "A"),
        Err(SolcError::ArtifactNotFound(..))
    ));

    let valid = cache.read_artifacts::<serde_json::Value>().unwrap();
    assert!(!valid.contains_key(&source));
    assert!(valid.find_first("B").is_some());

    let rebuilt = project.compile().unwrap();
    rebuilt.assert_success();
    assert_eq!(rebuilt.compiled_artifacts().find_first("A"), original.find_first("A"));
    assert!(rebuilt.cached_artifacts().find_first("B").is_some());
    assert!(project.compile().unwrap().is_unchanged());

    // An ABI-only repair can reuse B, but cannot promise bytecode for the whole profile.
    uncached.compile_file(&source).unwrap().assert_success();
    let mut abi = project.project().clone();
    abi.settings.solc.output_selection = OutputSelection::common_output_selection(["abi".into()]);
    let partial = abi.compile().unwrap();
    partial.assert_success();
    assert!(partial.compiled_artifacts().find_first("A").unwrap().bytecode.is_none());
    assert!(partial.cached_artifacts().find_first("B").is_some());
    assert!(abi.compile().unwrap().is_unchanged());

    let full = project.compile().unwrap();
    full.assert_success();
    assert_eq!(full.compiled_artifacts().find_first("A"), original.find_first("A"));
    assert_eq!(full.find_first("B"), original.find_first("B"));
    assert!(project.compile().unwrap().is_unchanged());
}

#[test]
fn cached_compile_recovers_legacy_artifact_after_ast_only_build() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    let source = project.add_basic_source("A", "^0.8.0").unwrap();
    let compile = |project| {
        let output =
            ProjectCompiler::new(project).unwrap().with_preprocessor(Noop).compile().unwrap();
        output.assert_success();
        output
    };
    let original = compile(project.project());
    assert!(original.find_first("A").unwrap().bytecode.is_some());

    // Manifests written before artifact hashing have no content hash.
    let mut cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    for artifact in cache.files.values_mut().flat_map(|entry| entry.artifacts_mut()) {
        artifact.content_hash = None;
    }
    cache.write(project.cache_path()).unwrap();

    // A direct lookup can still inspect a legacy file, but the compiler must rebuild it.
    let legacy = project.project().read_cache_file().unwrap();
    assert_eq!(Some(&legacy.read_artifact(&source, "A").unwrap()), original.find_first("A"));
    assert!(legacy.read_artifacts::<serde_json::Value>().unwrap().is_empty());

    let mut ast = project.project().clone();
    ast.settings.solc.output_selection = OutputSelection::ast_output_selection();
    let output = compile(&ast);
    assert!(output.compiled_artifacts().is_empty());
    assert!(!output.output().sources.0.is_empty());
    assert!(compile(&ast).output().build_infos.is_empty());

    let rebuilt = compile(project.project());
    assert_eq!(rebuilt.compiled_artifacts().find_first("A"), original.find_first("A"));
    let cached = compile(project.project());
    assert!(cached.is_unchanged());
    assert_eq!(cached.find_first("A"), original.find_first("A"));
}

#[test]
fn cached_compile_recovers_after_artifactless_repair() {
    for (file, source, selection) in [
        ("A.yul", r#"object "A" { code { stop() } }"#, OutputSelection::ast_output_selection()),
        (
            "Free.sol",
            "pragma solidity ^0.8.0; function f() pure {}",
            OutputSelection::common_output_selection(["abi".into()]),
        ),
    ] {
        for preprocess in [false, true] {
            let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
            project.set_solc("0.8.30");
            fs::write(project.paths().sources.join(file), source).unwrap();
            let compile = |project| {
                let compiler = ProjectCompiler::new(project).unwrap();
                let compiler = if preprocess { compiler.with_preprocessor(Noop) } else { compiler };
                let output = compiler.compile().unwrap();
                output.assert_success();
                output
            };
            let original = compile(project.project());
            let (id, artifact) = original.artifact_ids().next().unwrap();
            fs::write(id.path, "{}").unwrap();

            // Neither source declares a Solidity contract, but both can produce artifacts.
            let mut narrow = project.project().clone();
            narrow.settings.solc.output_selection = selection.clone();
            let repaired = compile(&narrow);
            assert!(!repaired.output().build_infos.is_empty());
            assert!(repaired.artifacts().next().is_none());
            assert!(compile(&narrow).output().build_infos.is_empty());

            let rebuilt = compile(project.project());
            assert_eq!(rebuilt.compiled_artifacts().find_first(&id.name), Some(artifact), "{file}");
            let cached = compile(project.project());
            assert_eq!(cached.cached_artifacts().find_first(&id.name), Some(artifact), "{file}");
        }
    }
}

#[test]
fn cached_compile_recovers_after_ast_only_repair_in_another_profile() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.set_solc("0.8.30");
    let source = tmp.add_basic_source("A", "^0.8.0").unwrap();
    let mut default = tmp.project().clone();
    default.cached = false;
    let mut optimized = tmp.project().settings.clone();
    optimized.solc.optimizer.enabled = Some(true);
    optimized.solc.optimizer.runs = Some(10000);
    tmp.project_mut().additional_settings.insert("optimized".into(), optimized);
    tmp.project_mut().restrictions.entry(source).or_default().solc.optimizer_runs.min = Some(10000);
    let original = tmp.compile().unwrap();
    original.assert_success();
    let (id, artifact) = original.artifact_ids().next().unwrap();
    assert_eq!(id.profile, "optimized");

    // Overwrite the optimized artifact without updating the cache, then repair only its AST.
    let expected = default.compile().unwrap();
    expected.assert_success();
    assert!(expected.compiled_artifacts().has_artifact(&id.path));
    let expected = expected.find_first("A").unwrap();
    assert_ne!(artifact, expected);
    assert!(expected.bytecode.is_some());
    tmp.project_mut().additional_settings.get_mut("optimized").unwrap().solc.output_selection =
        OutputSelection::ast_output_selection();
    let repair = tmp.compile().unwrap();
    repair.assert_success();
    assert!(repair.artifacts().next().is_none());
    assert!(!repair.output().build_infos.is_empty());
    assert!(tmp.compile().unwrap().output().build_infos.is_empty());

    // The default profile already requested bytecode before the repair.
    tmp.project_mut().restrictions.clear();
    let rebuilt = tmp.compile().unwrap();
    rebuilt.assert_success();
    assert_eq!(rebuilt.compiled_artifacts().find_first("A"), Some(expected));
    let warm = tmp.compile().unwrap();
    warm.assert_success();
    assert_eq!(warm.cached_artifacts().find_first("A"), Some(expected));
}

#[test]
fn cached_compile_recovers_after_ast_only_edit() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_basic_source("A", "^0.8.0").unwrap();
    project.compile().unwrap().assert_success();

    // Editing the source removes its old entry before the AST-only build.
    project.add_source("A", "pragma solidity ^0.8.0; contract A { uint x; }").unwrap();
    let mut ast = project.project().clone();
    ast.settings.solc.output_selection = OutputSelection::ast_output_selection();
    ast.compile().unwrap().assert_success();
    assert!(ast.compile().unwrap().output().build_infos.is_empty());
    let full = project.compile().unwrap();
    assert!(full.compiled_artifacts().find_first("A").unwrap().bytecode.is_some());
    assert!(project.compile().unwrap().is_unchanged());
}

#[test]
fn partial_compile_ignores_out_of_scope_artifacts() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let a = project.add_basic_source("A", "^0.8.10").unwrap();
    let b = project.add_basic_source("B", "^0.8.10").unwrap();

    project.compile().unwrap().assert_success();

    let cache = CompilerCache::<MultiCompilerSettings>::read_joined(project.paths()).unwrap();
    let b_artifact = cache.entry(&b).unwrap().find_artifact_path("B").unwrap();
    fs::write(b_artifact, "invalid artifact").unwrap();

    let compiled = project.project().compile_file(&a).unwrap();
    compiled.assert_success();
    assert!(compiled.is_unchanged());
    assert!(compiled.find(&a, "A").is_some());
    assert!(compiled.find(&b, "B").is_none());
}

fn copy_dir_all(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst.join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

// Runs both `flatten` implementations, asserts that their outputs match and runs additional checks
// against the output.
fn test_flatteners(project: &TempProject, target: &Path, additional_checks: fn(&str)) {
    let target = canonicalize(target).unwrap();
    let result =
        project.project().paths.clone().with_language::<SolcLanguage>().flatten(&target).unwrap();
    let solc_result = Flattener::new(project.project().clone(), &target).unwrap().flatten();

    assert_eq!(result, solc_result);

    additional_checks(&result);
}

// <https://github.com/foundry-rs/foundry/issues/7239>
#[test]
fn can_flatten_named_import_through_intermediary() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "Test",
            r#"pragma solidity ^0.8.10;
contract Test {}
contract Sibling {}
"#,
        )
        .unwrap();
    project
        .add_source(
            "Test2",
            r#"pragma solidity ^0.8.10;
contract Test2 {}
"#,
        )
        .unwrap();
    project
        .add_source(
            "Intermediary",
            r#"pragma solidity ^0.8.10;
import {Test} from "./Test.sol";
import {Test2} from "./Test2.sol";
"#,
        )
        .unwrap();
    let target = project
        .add_source(
            "A",
            r#"pragma solidity ^0.8.10;
import {Test as Base} from "./Intermediary.sol";
contract A is Base {}
"#,
        )
        .unwrap();

    let target = canonicalize(target).unwrap();
    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r#"pragma solidity ^0.8.10;

// src/Test.sol

contract Test {}
contract Sibling {}

// src/A.sol

contract A is Test {}
"#
    );

    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[test]
fn can_flatten_with_additional_settings_profile() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project.add_source("Base", "contract Base {}\n").unwrap();
    let target = project
        .add_source(
            "A",
            r#"import {Base} from "./Base.sol";
contract A is Base {}
"#,
        )
        .unwrap();

    let mut optimized_settings = project.project().settings.clone();
    optimized_settings.solc.optimizer.enabled = Some(true);
    optimized_settings.solc.optimizer.runs = Some(10_000);
    optimized_settings.solc.output_selection = OutputSelection::default_output_selection();
    project.project_mut().additional_settings.insert("optimized".to_string(), optimized_settings);
    project.project_mut().restrictions.insert(
        target.clone(),
        RestrictionsWithVersion {
            restrictions: MultiCompilerRestrictions {
                solc: SolcRestrictions {
                    optimizer_runs: Restriction { min: Some(10_000), ..Default::default() },
                    ..Default::default()
                },
                ..Default::default()
            },
            version: None,
            compiler: None,
        },
    );

    let target = canonicalize(target).unwrap();
    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r#"// src/Base.sol
contract Base {}

// src/A.sol

contract A is Base {}
"#
    );

    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[test]
fn can_flatten_multi_hop_renamed_import() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project.add_source("Original", "contract Original {}\n").unwrap();
    project.add_source("Unused", "contract Unused {}\n").unwrap();
    project
        .add_source(
            "Intermediary",
            r#"import {Original as Renamed} from "./Original.sol";
import {Unused} from "./Unused.sol";
"#,
        )
        .unwrap();
    let target = project
        .add_source(
            "A",
            r#"import {Renamed} from "./Intermediary.sol";
contract A is Renamed {}
"#,
        )
        .unwrap();

    let target = canonicalize(target).unwrap();
    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r#"// src/Original.sol
contract Original {}

// src/A.sol

contract A is Original {}
"#
    );

    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[test]
fn can_flatten_plain_import_through_intermediary() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project.add_source("Test", "contract Test {}\n").unwrap();
    project.add_source("Test2", "contract Test2 {}\n").unwrap();
    project
        .add_source(
            "Intermediary",
            r#"import {Test} from "./Test.sol";
import {Test2} from "./Test2.sol";
"#,
        )
        .unwrap();
    let target = project
        .add_source(
            "A",
            r#"import "./Intermediary.sol";
contract A is Test {}
"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &canonicalize(target).unwrap())
        .unwrap()
        .flatten();
    assert!(result.contains("contract Test {}"));
    assert!(result.contains("contract Test2 {}"));
    assert!(result.contains("// src/Intermediary.sol"));

    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[test]
fn can_flatten_overloads_through_intermediary() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "Uint",
            "function convert(uint256 value) pure returns (uint256) { return value; }",
        )
        .unwrap();
    project
        .add_source(
            "Address",
            "function convert(address value) pure returns (address) { return value; }",
        )
        .unwrap();
    project.add_source("Unused", "contract Unused {}\n").unwrap();
    project
        .add_source(
            "Intermediary",
            r#"import "./Uint.sol";
import "./Address.sol";
import "./Unused.sol";
"#,
        )
        .unwrap();
    let target = project
        .add_source(
            "A",
            r#"import {convert} from "./Intermediary.sol";
contract A {
    function values(uint256 number, address account) external pure {
        convert(number);
        convert(account);
    }
}
"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &canonicalize(target).unwrap())
        .unwrap()
        .flatten();
    assert!(result.contains("function convert_1(uint256 value)"));
    assert!(result.contains("function convert_0(address value)"));
    assert!(!result.contains("contract Unused"), "{result}");
    assert!(!result.contains("// src/Intermediary.sol"));

    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[test]
fn can_flatten_namespace_import_through_intermediary() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project.add_source("Test", "contract Test {}\n").unwrap();
    project.add_source("Test2", "contract Test2 {}\n").unwrap();
    project
        .add_source(
            "Intermediary",
            r#"import {Test} from "./Test.sol";
import {Test2} from "./Test2.sol";
"#,
        )
        .unwrap();
    let target = project
        .add_source(
            "A",
            r#"import * as Types from "./Intermediary.sol";
contract A is Types.Test {}
"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &canonicalize(target).unwrap())
        .unwrap()
        .flatten();
    assert!(result.contains("contract Test {}"));
    assert!(result.contains("contract Test2 {}"));
    assert!(result.contains("// src/Intermediary.sol"));

    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[test]
fn can_flatten_file_with_external_lib() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/hardhat-sample");
    let paths = ProjectPathsConfig::builder()
        .sources(root.join("contracts"))
        .lib(root.join("node_modules"));
    let project = TempProject::<MultiCompiler>::new(paths).unwrap();

    let target = root.join("contracts").join("Greeter.sol");

    test_flatteners(&project, &target, |result| {
        assert!(!result.contains("import"));
        assert!(result.contains("library console"));
        assert!(result.contains("contract Greeter"));
    });
}

#[test]
fn can_flatten_file_in_dapp_sample() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/dapp-sample");
    let paths = ProjectPathsConfig::builder().sources(root.join("src")).lib(root.join("lib"));
    let project = TempProject::<MultiCompiler>::new(paths).unwrap();

    let target = root.join("src/Dapp.t.sol");

    test_flatteners(&project, &target, |result| {
        assert!(!result.contains("import"));
        assert!(result.contains("contract DSTest"));
        assert!(result.contains("contract Dapp"));
        assert!(result.contains("contract DappTest"));
    });
}

#[test]
fn can_flatten_unique() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "A",
            r#"
pragma solidity ^0.8.10;
import "./C.sol";
import "./B.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r#"
pragma solidity ^0.8.10;
import "./C.sol";
contract B { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "C",
            r#"
pragma solidity ^0.8.10;
import "./A.sol";
contract C { }
"#,
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r#"pragma solidity ^0.8.10;

// src/B.sol

contract B { }

// src/C.sol

contract C { }

// src/A.sol

contract A { }
"#
        );
    });
}

#[test]
fn can_flatten_experimental_pragma() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "A",
            r#"
pragma solidity ^0.8.10;
pragma experimental ABIEncoderV2;
import "./C.sol";
import "./B.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r#"
pragma solidity ^0.8.10;
pragma experimental ABIEncoderV2;
import "./C.sol";
contract B { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "C",
            r#"
pragma solidity ^0.8.10;
pragma experimental ABIEncoderV2;
import "./A.sol";
contract C { }
"#,
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r"pragma solidity ^0.8.10;
pragma experimental ABIEncoderV2;

// src/B.sol

contract B { }

// src/C.sol

contract C { }

// src/A.sol

contract A { }
"
        );
    });
}

#[test]
fn cannot_flatten_on_failure() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "Lib",
            r#"// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.10;

library Lib {}
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "Contract",
            r#"// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.10;

import { Lib } from "./Lib.sol";

// Intentionally erroneous code
contract Contract {
    failure();
}
"#,
        )
        .unwrap();

    let result = project.paths().clone().with_language::<SolcLanguage>().flatten(target.as_path());
    println!("{}", result.unwrap_err());
}

#[test]
fn can_flatten_multiline() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "A",
            r#"
pragma solidity ^0.8.10;
import "./C.sol";
import {
    IllegalArgument,
    IllegalState
} from "./Errors.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "Errors",
            r"
pragma solidity ^0.8.10;
error IllegalArgument();
error IllegalState();
",
        )
        .unwrap();

    project
        .add_source(
            "C",
            r"
pragma solidity ^0.8.10;
contract C { }
",
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r"pragma solidity ^0.8.10;

// src/C.sol

contract C { }

// src/Errors.sol

error IllegalArgument();
error IllegalState();

// src/A.sol

contract A { }
"
        );
    });
}

#[test]
fn can_flatten_remove_extra_spacing() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "A",
            r#"pragma solidity ^0.8.10;
import "./C.sol";
import "./B.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r#"// This is a B Contract
pragma solidity ^0.8.10;

import "./C.sol";

contract B { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "C",
            r"pragma solidity ^0.8.10;
contract C { }
",
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r"pragma solidity ^0.8.10;

// src/C.sol

contract C { }

// src/B.sol
// This is a B Contract

contract B { }

// src/A.sol

contract A { }
"
        );
    });
}

#[test]
fn can_flatten_with_alias() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "Contract",
            r#"pragma solidity ^0.8.10;

import { ParentContract as Parent } from "./Parent.sol";
import { AnotherParentContract as AnotherParent } from "./AnotherParent.sol";
import { PeerContract as Peer } from "./Peer.sol";
import { MathLibrary as Math } from "./Math.sol";
import * as Lib from "./SomeLib.sol";

contract Contract is Parent,
    AnotherParent {
    using Math for uint256;

    string public usingString = "using Math for uint256;";
    string public inheritanceString = "\"Contract is Parent {\"";
    string public castString = 'Peer(smth) ';
    string public methodString = '\' Math.max()';

    Peer public peer;

    constructor(address _peer) {
        peer = Peer(_peer);
        peer = new Peer();
        uint256 x = Math.minusOne(Math.max());
    }
}
"#,
        )
        .unwrap();

    project
        .add_source(
            "Parent",
            r"pragma solidity ^0.8.10;

contract ParentContract { }
",
        )
        .unwrap();

    project
        .add_source(
            "AnotherParent",
            r"pragma solidity ^0.8.10;

contract AnotherParentContract { }
",
        )
        .unwrap();

    project
        .add_source(
            "Peer",
            r"pragma solidity ^0.8.10;

contract PeerContract { }
",
        )
        .unwrap();

    project
        .add_source(
            "Math",
            r"pragma solidity ^0.8.10;

library MathLibrary {
    function minusOne(uint256 val) internal returns (uint256) {
        return val - 1;
    }

    function max() internal returns (uint256) {
        return type(uint256).max;
    }

    function diffMax(uint256 value) internal returns (uint256) {
        return type(uint256).max - value;
    }
}
",
        )
        .unwrap();

    project
        .add_source(
            "SomeLib",
            r"pragma solidity ^0.8.10;

library SomeLib { }
",
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r#"pragma solidity ^0.8.10;

// src/AnotherParent.sol

contract AnotherParentContract { }

// src/Math.sol

library MathLibrary {
    function minusOne(uint256 val) internal returns (uint256) {
        return val - 1;
    }

    function max() internal returns (uint256) {
        return type(uint256).max;
    }

    function diffMax(uint256 value) internal returns (uint256) {
        return type(uint256).max - value;
    }
}

// src/Parent.sol

contract ParentContract { }

// src/Peer.sol

contract PeerContract { }

// src/SomeLib.sol

library SomeLib { }

// src/Contract.sol

contract Contract is ParentContract,
    AnotherParentContract {
    using MathLibrary for uint256;

    string public usingString = "using Math for uint256;";
    string public inheritanceString = "\"Contract is Parent {\"";
    string public castString = 'Peer(smth) ';
    string public methodString = '\' Math.max()';

    PeerContract public peer;

    constructor(address _peer) {
        peer = PeerContract(_peer);
        peer = new PeerContract();
        uint256 x = MathLibrary.minusOne(MathLibrary.max());
    }
}
"#
        );
    });
}

#[test]
fn can_flatten_with_version_pragma_after_imports() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "A",
            r#"
pragma solidity ^0.8.10;

import * as B from "./B.sol";

contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r#"
import {D} from "./D.sol";
pragma solidity ^0.8.10;
import * as C from "./C.sol";
contract B { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "C",
            r"
pragma solidity ^0.8.10;
contract C { }
",
        )
        .unwrap();

    project
        .add_source(
            "D",
            r"
pragma solidity ^0.8.10;
contract D { }
",
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r#"pragma solidity ^0.8.10;

// src/C.sol

contract C { }

// src/D.sol

contract D { }

// src/B.sol

contract B { }

// src/A.sol

contract A { }
"#
        );
    });
}

#[test]
fn can_flatten_with_duplicates() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "Foo.sol",
            r#"
pragma solidity ^0.8.10;

contract Foo {
    function foo() public pure returns (uint256) {
        return 1;
    }
}

contract Bar is Foo {}
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "Bar.sol",
            r#"
pragma solidity ^0.8.10;
import {Foo} from "./Foo.sol";

contract Bar is Foo {}
"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity ^0.8.10;

// src/Foo.sol

contract Foo {
    function foo() public pure returns (uint256) {
        return 1;
    }
}

contract Bar_0 is Foo {}

// src/Bar.sol

contract Bar_1 is Foo {}
"
    );
}

#[test]
fn can_flatten_complex_aliases_setup_with_duplicates() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A.sol",
            r#"
pragma solidity ^0.8.10;

contract A {
    type SomeCustomValue is uint256;

    struct SomeStruct {
        uint256 field;
    }

    enum SomeEnum { VALUE1, VALUE2 }

    function foo() public pure returns (uint256) {
        return 1;
    }
}
"#,
        )
        .unwrap();

    project
        .add_source(
            "B.sol",
            r#"
pragma solidity ^0.8.10;
import "./A.sol" as A_File;

contract A is A_File.A {}
"#,
        )
        .unwrap();

    project
        .add_source(
            "C.sol",
            r#"
pragma solidity ^0.8.10;
import "./B.sol" as B_File;

contract A is B_File.A_File.A {}
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "D.sol",
            r#"
pragma solidity ^0.8.10;
import "./C.sol" as C_File;

C_File.B_File.A_File.A.SomeCustomValue constant fileLevelValue = C_File.B_File.A_File.A.SomeCustomValue.wrap(1);

contract D is C_File.B_File.A_File.A {
    C_File.B_File.A_File.A.SomeStruct public someStruct;
    C_File.B_File.A_File.A.SomeEnum public someEnum = C_File.B_File.A_File.A.SomeEnum.VALUE1;

    constructor() C_File.B_File.A_File.A() {
        someStruct = C_File.B_File.A_File.A.SomeStruct(1);
        someEnum = C_File.B_File.A_File.A.SomeEnum.VALUE2;
    }

    function getSelector() public pure returns (bytes4) {
        return C_File.B_File.A_File.A.foo.selector;
    }

    function getEnumValue1() public pure returns (C_File.B_File.A_File.A.SomeEnum) {
        return C_File.B_File.A_File.A.SomeEnum.VALUE1;
    }

    function getStruct() public pure returns (C_File.B_File.A_File.A.SomeStruct memory) {
        return C_File.B_File.A_File.A.SomeStruct(1);
    }
}
"#,).unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity ^0.8.10;

// src/A.sol

contract A_0 {
    type SomeCustomValue is uint256;

    struct SomeStruct {
        uint256 field;
    }

    enum SomeEnum { VALUE1, VALUE2 }

    function foo() public pure returns (uint256) {
        return 1;
    }
}

// src/B.sol

contract A_1 is A_0 {}

// src/C.sol

contract A_2 is A_0 {}

// src/D.sol

A_0.SomeCustomValue constant fileLevelValue = A_0.SomeCustomValue.wrap(1);

contract D is A_0 {
    A_0.SomeStruct public someStruct;
    A_0.SomeEnum public someEnum = A_0.SomeEnum.VALUE1;

    constructor() A_0() {
        someStruct = A_0.SomeStruct(1);
        someEnum = A_0.SomeEnum.VALUE2;
    }

    function getSelector() public pure returns (bytes4) {
        return A_0.foo.selector;
    }

    function getEnumValue1() public pure returns (A_0.SomeEnum) {
        return A_0.SomeEnum.VALUE1;
    }

    function getStruct() public pure returns (A_0.SomeStruct memory) {
        return A_0.SomeStruct(1);
    }
}
"
    );
}

// https://github.com/foundry-rs/compilers/issues/34
#[test]
fn can_flatten_34_repro() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let target = project
        .add_source(
            "FlieA.sol",
            r#"pragma solidity ^0.8.10;
import {B} from "./FileB.sol";

interface FooBar {
    function foo() external;
}
contract A {
    function execute() external {
        FooBar(address(0)).foo();
    }
}"#,
        )
        .unwrap();

    project
        .add_source(
            "FileB.sol",
            r#"pragma solidity ^0.8.10;

interface FooBar {
    function bar() external;
}
contract B {
    function execute() external {
        FooBar(address(0)).bar();
    }
}"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r#"pragma solidity ^0.8.10;

// src/FileB.sol

interface FooBar_0 {
    function bar() external;
}
contract B {
    function execute() external {
        FooBar_0(address(0)).bar();
    }
}

// src/FlieA.sol

interface FooBar_1 {
    function foo() external;
}
contract A {
    function execute() external {
        FooBar_1(address(0)).foo();
    }
}
"#
    );
}

#[test]
fn can_flatten_experimental_in_other_file() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A.sol",
            r#"
pragma solidity 0.6.12;
pragma experimental ABIEncoderV2;

contract A {}
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "B.sol",
            r#"
pragma solidity 0.6.12;

import "./A.sol";

contract B is A {}
"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity =0.6.12;
pragma experimental ABIEncoderV2;

// src/A.sol

contract A {}

// src/B.sol

contract B is A {}
"
    );
}

#[test]
fn can_detect_type_error() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "Contract",
            r#"
    pragma solidity ^0.8.10;

   contract Contract {
        function xyz() public {
            require(address(0), "Error");
        }
   }
   "#,
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    assert!(compiled.has_compiler_errors());
}

#[test]
fn can_flatten_aliases_with_pragma_and_license_after_source() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A",
            r#"pragma solidity ^0.8.10;
contract A { }
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "B",
            r#"contract B is AContract {}
import {A as AContract} from "./A.sol";
pragma solidity ^0.8.10;"#,
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r"pragma solidity ^0.8.10;

// src/A.sol

contract A { }

// src/B.sol
contract B is A {}
"
        );
    });
}

#[test]
fn can_flatten_rename_inheritdocs() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "DuplicateA",
            r#"pragma solidity ^0.8.10;
contract A {}
"#,
        )
        .unwrap();

    project
        .add_source(
            "A",
            r#"pragma solidity ^0.8.10;
import {A as OtherName} from "./DuplicateA.sol";

contract A {
    /// Documentation
    function foo() public virtual {}
}
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "B",
            r#"pragma solidity ^0.8.10;
import {A} from "./A.sol";

contract B is A {
    /// @inheritdoc A
    function foo() public override {}
}"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity ^0.8.10;

// src/DuplicateA.sol

contract A_0 {}

// src/A.sol

contract A_1 {
    /// Documentation
    function foo() public virtual {}
}

// src/B.sol

contract B is A_1 {
    /// @inheritdoc A_1
    function foo() public override {}
}
"
    );
}

#[test]
fn can_flatten_rename_inheritdocs_alias() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A",
            r#"pragma solidity ^0.8.10;

contract A {
    /// Documentation
    function foo() public virtual {}
}
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "B",
            r#"pragma solidity ^0.8.10;
import {A as Alias} from "./A.sol";

contract B is Alias {
    /// @inheritdoc Alias
    function foo() public override {}
}"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity ^0.8.10;

// src/A.sol

contract A {
    /// Documentation
    function foo() public virtual {}
}

// src/B.sol

contract B is A {
    /// @inheritdoc A
    function foo() public override {}
}
"
    );
}

#[test]
fn can_flatten_rename_user_defined_functions() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "CustomUint",
            r"
pragma solidity ^0.8.10;

type CustomUint is uint256;

function mul(CustomUint a, CustomUint b) pure returns(CustomUint) {
    return CustomUint.wrap(CustomUint.unwrap(a) * CustomUint.unwrap(b));
}

using {mul} for CustomUint global;",
        )
        .unwrap();

    project
        .add_source(
            "CustomInt",
            r"pragma solidity ^0.8.10;

type CustomInt is int256;

function mul(CustomInt a, CustomInt b) pure returns(CustomInt) {
    return CustomInt.wrap(CustomInt.unwrap(a) * CustomInt.unwrap(b));
}

using {mul} for CustomInt global;",
        )
        .unwrap();

    let target = project
        .add_source(
            "Target",
            r"pragma solidity ^0.8.10;

import {CustomInt} from './CustomInt.sol';
import {CustomUint} from './CustomUint.sol';

contract Foo {
    function mul(CustomUint a, CustomUint b) public returns(CustomUint) {
        return a.mul(b);
    }

    function mul(CustomInt a, CustomInt b) public returns(CustomInt) {
        return a.mul(b);
    }
}",
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity ^0.8.10;

// src/CustomInt.sol

type CustomInt is int256;

function mul_0(CustomInt a, CustomInt b) pure returns(CustomInt) {
    return CustomInt.wrap(CustomInt.unwrap(a) * CustomInt.unwrap(b));
}

using {mul_0} for CustomInt global;

// src/CustomUint.sol

type CustomUint is uint256;

function mul_1(CustomUint a, CustomUint b) pure returns(CustomUint) {
    return CustomUint.wrap(CustomUint.unwrap(a) * CustomUint.unwrap(b));
}

using {mul_1} for CustomUint global;

// src/Target.sol

contract Foo {
    function mul(CustomUint a, CustomUint b) public returns(CustomUint) {
        return a.mul_1(b);
    }

    function mul(CustomInt a, CustomInt b) public returns(CustomInt) {
        return a.mul_0(b);
    }
}
"
    );
}

#[test]
fn can_flatten_rename_global_functions() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "func1",
            r"pragma solidity ^0.8.10;

function func() view {}",
        )
        .unwrap();

    project
        .add_source(
            "func2",
            r"pragma solidity ^0.8.10;

function func(uint256 x) view returns(uint256) {
    return x + 1;
}",
        )
        .unwrap();

    let target = project
        .add_source(
            "Target",
            r"pragma solidity ^0.8.10;

import {func as func1} from './func1.sol';
import {func as func2} from './func2.sol';

contract Foo {
    constructor(uint256 x) {
        func1();
        func2(x);
    }
}",
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity ^0.8.10;

// src/func1.sol

function func_0() view {}

// src/func2.sol

function func_1(uint256 x) view returns(uint256) {
    return x + 1;
}

// src/Target.sol

contract Foo {
    constructor(uint256 x) {
        func_0();
        func_1(x);
    }
}
"
    );
}

#[test]
fn can_flatten_rename_in_assembly() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A",
            r"pragma solidity ^0.8.10;

uint256 constant a = 1;",
        )
        .unwrap();

    project
        .add_source(
            "B",
            r"pragma solidity ^0.8.10;

uint256 constant a = 2;",
        )
        .unwrap();

    let target = project
        .add_source(
            "Target",
            r"pragma solidity ^0.8.10;

import {a as a1} from './A.sol';
import {a as a2} from './B.sol';

contract Foo {
    function test() public returns(uint256 x) {
        assembly {
            x := mul(a1, a2)
        }
    }
}",
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        r"pragma solidity ^0.8.10;

// src/A.sol

uint256 constant a_0 = 1;

// src/B.sol

uint256 constant a_1 = 2;

// src/Target.sol

contract Foo {
    function test() public returns(uint256 x) {
        assembly {
            x := mul(a_0, a_1)
        }
    }
}
"
    );
}

#[test]
fn can_flatten_combine_pragmas() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A",
            r"pragma solidity >=0.5.0;

contract A {}",
        )
        .unwrap();

    let target = project
        .add_source(
            "B",
            r"pragma solidity <0.9.0;
import './A.sol';

contract B {}",
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r"pragma solidity <0.9.0 >=0.5.0;

// src/A.sol

contract A {}

// src/B.sol

contract B {}
"
        );
    });
}

#[test]
fn can_flatten_with_assembly_reference_suffix() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "A",
            r"pragma solidity >=0.5.0;

contract A {
    uint256 val;

    function useSuffix() public {
        bytes32 slot;
        assembly {
            slot := val.slot
        }
    }
}",
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r"pragma solidity >=0.5.0;

// src/A.sol

contract A {
    uint256 val;

    function useSuffix() public {
        bytes32 slot;
        assembly {
            slot := val.slot
        }
    }
}
"
        );
    });
}

#[test]
fn can_compile_single_files() {
    let tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    let f = tmp
        .add_contract(
            "examples/Foo",
            r"
    pragma solidity ^0.8.10;

    contract Foo {}
   ",
        )
        .unwrap();

    let compiled = tmp.project().compile_file(f.clone()).unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Foo").is_some());

    let bar = tmp
        .add_contract(
            "examples/Bar",
            r"
    pragma solidity ^0.8.10;

    contract Bar {}
   ",
        )
        .unwrap();

    let compiled = tmp.project().compile_files(vec![f, bar]).unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Foo").is_some());
    assert!(compiled.find_first("Bar").is_some());
}

#[test]
fn consistent_bytecode() {
    let tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    tmp.add_source(
        "LinkTest",
        r"
// SPDX-License-Identifier: MIT
library LibTest {
    function foobar(uint256 a) public view returns (uint256) {
    	return a * 100;
    }
}
contract LinkTest {
    function foo() public returns (uint256) {
        return LibTest.foobar(1);
    }
}
",
    )
    .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    let contract = compiled.find_first("LinkTest").unwrap();
    let bytecode = &contract.bytecode.as_ref().unwrap().object;
    assert!(bytecode.is_unlinked());
    let s = bytecode.as_str().unwrap();
    assert!(!s.starts_with("0x"));

    let s = serde_json::to_string(&bytecode).unwrap();
    assert_eq!(bytecode.clone(), serde_json::from_str(&s).unwrap());
}

#[test]
fn can_apply_libraries() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    tmp.add_source(
        "LinkTest",
        r#"
// SPDX-License-Identifier: MIT
import "./MyLib.sol";
contract LinkTest {
    function foo() public returns (uint256) {
        return MyLib.foobar(1);
    }
}
"#,
    )
    .unwrap();

    let lib = tmp
        .add_source(
            "MyLib",
            r"
// SPDX-License-Identifier: MIT
library MyLib {
    function foobar(uint256 a) public view returns (uint256) {
    	return a * 100;
    }
}
",
        )
        .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    assert!(compiled.find_first("MyLib").is_some());
    let contract = compiled.find_first("LinkTest").unwrap();
    let bytecode = &contract.bytecode.as_ref().unwrap().object;
    assert!(bytecode.is_unlinked());

    // provide the library settings to let solc link
    tmp.project_mut().settings.solc.libraries = BTreeMap::from([(
        lib,
        BTreeMap::from([("MyLib".to_string(), format!("{:?}", Address::ZERO))]),
    )])
    .into();
    tmp.project_mut().settings.solc.libraries.slash_paths();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    assert!(compiled.find_first("MyLib").is_some());
    let contract = compiled.find_first("LinkTest").unwrap();
    let bytecode = &contract.bytecode.as_ref().unwrap().object;
    assert!(!bytecode.is_unlinked());

    let libs = Libraries::parse(&[format!("./src/MyLib.sol:MyLib:{:?}", Address::ZERO)]).unwrap();
    // provide the library settings to let solc link
    tmp.project_mut().settings.solc.libraries =
        libs.apply(|libs| tmp.paths().apply_lib_remappings(libs));

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    assert!(compiled.find_first("MyLib").is_some());
    let contract = compiled.find_first("LinkTest").unwrap();
    let bytecode = &contract.bytecode.as_ref().unwrap().object;
    assert!(!bytecode.is_unlinked());
}

#[test]
fn can_ignore_warning_from_paths() {
    let setup_and_compile = |ignore_paths: Option<Vec<PathBuf>>| {
        let tmp = match ignore_paths {
            Some(paths) => TempProject::dapptools_with_ignore_paths(paths).unwrap(),
            None => TempProject::<MultiCompiler>::dapptools().unwrap(),
        };

        tmp.add_source(
            "LinkTest",
            r#"
                // SPDX-License-Identifier: MIT
                import "./MyLib.sol";
                contract LinkTest {
                    function foo() public returns (uint256) {
                    }
                }
            "#,
        )
        .unwrap();

        tmp.add_source(
            "MyLib",
            r"
                // SPDX-License-Identifier: MIT
                library MyLib {
                    function foobar(uint256 a) public view returns (uint256) {
                        return a * 100;
                    }
                }
            ",
        )
        .unwrap();

        tmp.compile().unwrap()
    };

    // Test without ignoring paths
    let compiled_without_ignore = setup_and_compile(None);
    compiled_without_ignore.assert_success();
    assert!(compiled_without_ignore.has_compiler_warnings());

    // Test with ignoring paths
    let paths_to_ignore = vec![Path::new("src").to_path_buf()];
    let compiled_with_ignore = setup_and_compile(Some(paths_to_ignore));
    compiled_with_ignore.assert_success();
    assert!(!compiled_with_ignore.has_compiler_warnings());
}
#[test]
fn can_apply_libraries_with_remappings() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    let remapping = tmp.paths().libraries[0].join("remapping");
    tmp.paths_mut()
        .remappings
        .push(Remapping::from_str(&format!("remapping/={}/", remapping.display())).unwrap());

    tmp.add_source(
        "LinkTest",
        r#"
// SPDX-License-Identifier: MIT
import "remapping/MyLib.sol";
contract LinkTest {
    function foo() public returns (uint256) {
        return MyLib.foobar(1);
    }
}
"#,
    )
    .unwrap();

    tmp.add_lib(
        "remapping/MyLib",
        r"
// SPDX-License-Identifier: MIT
library MyLib {
    function foobar(uint256 a) public view returns (uint256) {
    	return a * 100;
    }
}
",
    )
    .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    assert!(compiled.find_first("MyLib").is_some());
    let contract = compiled.find_first("LinkTest").unwrap();
    let bytecode = &contract.bytecode.as_ref().unwrap().object;
    assert!(bytecode.is_unlinked());

    let libs =
        Libraries::parse(&[format!("remapping/MyLib.sol:MyLib:{:?}", Address::ZERO)]).unwrap(); // provide the library settings to let solc link
    tmp.project_mut().settings.solc.libraries =
        libs.apply(|libs| tmp.paths().apply_lib_remappings(libs));
    tmp.project_mut().settings.solc.libraries.slash_paths();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    assert!(compiled.find_first("MyLib").is_some());
    let contract = compiled.find_first("LinkTest").unwrap();
    let bytecode = &contract.bytecode.as_ref().unwrap().object;
    assert!(!bytecode.is_unlinked());
}

#[test]
fn can_detect_invalid_version() {
    let tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    let content = r"
    pragma solidity ^0.100.10;
    contract A {}
   ";
    tmp.add_source("A", content).unwrap();

    let out = tmp.compile().unwrap_err();
    match out {
        SolcError::Message(err) => {
            assert_eq!(
                err,
                format!(
                    "Encountered invalid compiler version in src{MAIN_SEPARATOR}A.sol: No compiler version exists that matches the version requirement: ^0.100.10"
                )
            );
        }
        _ => {
            unreachable!()
        }
    }
}

#[test]
fn solar_resolves_mixed_exact_pragmas() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.add_source("A", "pragma solidity =0.8.19; contract A {}").unwrap();
    tmp.add_source("B", "pragma solidity =0.8.28; contract B {}").unwrap();

    let solar = Version::parse("0.8.38+commit.3a70399.solar.0.2.0").unwrap();
    tmp.project_mut().compiler.solc =
        Some(SolcCompiler::Specific(Solc::new_with_version("/nonexistent/solar", solar)));
    let graph = Graph::<MultiCompilerParser>::resolve(tmp.paths()).unwrap();
    let resolved = graph.into_sources_by_version(tmp.project()).unwrap();
    let mut versions = resolved
        .sources
        .values()
        .flatten()
        .map(|(version, ..)| version.to_string())
        .collect::<Vec<_>>();
    versions.sort();
    assert_eq!(
        versions,
        ["0.8.19+commit.3a70399.solar.0.2.0", "0.8.28+commit.3a70399.solar.0.2.0"]
    );

    // A solc binary still serves only its own version.
    tmp.project_mut().compiler.solc = Some(SolcCompiler::Specific(Solc::new_with_version(
        "/nonexistent/solc",
        Version::new(0, 8, 38),
    )));
    let graph = Graph::<MultiCompilerParser>::resolve(tmp.paths()).unwrap();
    assert!(graph.into_sources_by_version(tmp.project()).is_err());
}

// A file restricted to another compiler resolves to its versions, and its imports build with it
// and on their own with the project's compiler.
#[test]
fn restricted_files_resolve_with_their_compiler() {
    let solar = Solc::new_with_version(
        "/nonexistent/solar",
        Version::parse("0.8.30+commit.3a70399.solar.0.2.0").unwrap(),
    );
    let resolve = |tmp: &TempProject<MultiCompiler>| {
        let graph = Graph::<MultiCompilerParser>::resolve(tmp.paths()).unwrap();
        let resolved = graph.into_sources_by_version(tmp.project()).unwrap();
        let mut versions = resolved
            .sources
            .into_values()
            .flatten()
            .flat_map(|(version, sources, _)| {
                sources.into_iter().map(move |(path, _)| {
                    format!("{} {version}", path.file_stem().unwrap().to_string_lossy())
                })
            })
            .collect::<Vec<_>>();
        versions.sort();
        versions
    };
    let restrict = |tmp: &mut TempProject<MultiCompiler>, path, build: &BuildMetadata| {
        let restriction =
            RestrictionsWithVersion { compiler: Some(build.clone()), ..Default::default() };
        tmp.project_mut().restrictions.insert(path, restriction);
    };

    let svm = BuildMetadata::new(SVM_BUILD).unwrap();

    // Solar builds the project, and solc releases build the files restricted to them.
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.add_source("Lib", "pragma solidity >=0.7.6; library Lib {}").unwrap();
    let old = tmp.add_source("Old", "pragma solidity =0.7.6; import \"./Lib.sol\";").unwrap();
    tmp.add_source("Range", "pragma solidity >=0.7.6 <0.8.19; contract Range {}").unwrap();
    tmp.project_mut().compiler.solc = Some(SolcCompiler::Specific(solar.clone()));
    restrict(&mut tmp, old, &svm);
    assert_eq!(
        resolve(&tmp),
        [
            "Lib 0.7.6+svm",
            "Lib 0.8.18+commit.3a70399.solar.0.2.0",
            "Old 0.7.6+svm",
            "Range 0.8.18+commit.3a70399.solar.0.2.0",
        ]
    );

    // A solc release builds a restricted file apart from a configured compiler of its version.
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.add_source("A", "pragma solidity =0.7.6; contract A {}").unwrap();
    let b = tmp.add_source("B", "pragma solidity =0.7.6; contract B {}").unwrap();
    let custom = Solc::new_with_version("/nonexistent/solc", Version::new(0, 7, 6));
    tmp.project_mut().compiler.solc = Some(SolcCompiler::Specific(custom));
    restrict(&mut tmp, b, &svm);
    assert_eq!(resolve(&tmp), ["A 0.7.6", "B 0.7.6+svm"]);

    // Solc releases build the project, and Solar builds the files restricted to it.
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.add_source("Pinned", "pragma solidity =0.8.19; contract Pinned {}").unwrap();
    let test = tmp.add_source("Test", "pragma solidity ^0.8.0; contract Test {}").unwrap();
    restrict(&mut tmp, test, &BuildMetadata::new("solar.0.2.0").unwrap());
    tmp.project_mut().compiler.restricted_solc.push(solar);
    assert_eq!(resolve(&tmp), ["Pinned 0.8.19", "Test 0.8.30+commit.3a70399.solar.0.2.0"]);

    // Files restricted to another compiler don't need the project's.
    fs::remove_file(tmp.paths().sources.join("Pinned.sol")).unwrap();
    tmp.project_mut().compiler.solc = None;
    assert_eq!(resolve(&tmp), ["Test 0.8.30+commit.3a70399.solar.0.2.0"]);
}

#[cfg(unix)]
#[test]
fn switching_from_solc_to_solar_recompiles() {
    let solc = Solc::find_or_install(&Version::new(0, 8, 19)).unwrap();
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.add_source("A", "pragma solidity =0.8.19; contract A {}").unwrap();
    tmp.project_mut().compiler.solc = Some(SolcCompiler::Specific(solc.clone()));
    tmp.compile().unwrap().assert_success();

    // Stands in for Solar: it reports a Solar version and compiles with the same solc.
    let solar = tmp.root().join("solar");
    fs::write(
        &solar,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n*--version*) echo 'Version: 0.8.37+commit.3a70399.solar.0.2.0';;\n*) exec '{}' \"$@\";;\nesac\n",
            solc.solc.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&solar, fs::Permissions::from_mode(0o755)).unwrap();
    tmp.project_mut().compiler.solc = Some(SolcCompiler::Specific(Solc::new(&solar).unwrap()));
    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
}

#[cfg(unix)]
#[test]
fn solar_reports_solc_version_under_any_name() {
    let tmp = tempfile::tempdir().unwrap();
    // Stands in for Solar installed as `solc`: like Solar, it prints its native version unless
    // `SOLC_WRAPPER=1` is set.
    let solar = tmp.path().join("solc");
    fs::write(
        &solar,
        "#!/bin/sh\nif [ \"$SOLC_WRAPPER\" = 1 ]; then\necho 'solar the Solidity compiler'\necho 'Version: 0.8.37+commit.82e7755.solar.0.2.0'\nelse\necho 'solar Version: 0.2.0'\necho 'Build Profile: dist'\nfi\n",
    )
    .unwrap();
    fs::set_permissions(&solar, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        Solc::new(&solar).unwrap().version,
        Version::parse("0.8.37+commit.82e7755.solar.0.2.0").unwrap()
    );
}

#[test]
fn test_severity_warnings() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    // also treat warnings as error
    tmp.project_mut().compiler_severity_filter = Severity::Warning;

    let content = r"
    pragma solidity =0.8.13;
    contract A {}
   ";
    tmp.add_source("A", content).unwrap();

    let out = tmp.compile().unwrap();
    assert!(out.output().has_error(&[], &[], &[], &Severity::Warning));

    let content = r"
    // SPDX-License-Identifier: MIT OR Apache-2.0
    pragma solidity =0.8.13;
    contract A {}
   ";
    tmp.add_source("A", content).unwrap();

    let out = tmp.compile().unwrap();
    assert!(!out.output().has_error(&[], &[], &[], &Severity::Warning));

    let content = r"
    // SPDX-License-Identifier: MIT OR Apache-2.0
    pragma solidity =0.8.13;
    contract A {
      function id(uint111 value) external pure returns (uint256) {
        return 0;
      }
    }
   ";
    tmp.add_source("A", content).unwrap();

    let out = tmp.compile().unwrap();
    assert!(out.output().has_error(&[], &[], &[], &Severity::Warning));
}

#[test]
fn can_recompile_with_changes() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.project_mut().paths.allowed_paths = BTreeSet::from([tmp.root().join("modules")]);

    let content = r#"
    pragma solidity ^0.8.10;
    import "../modules/B.sol";
    contract A {}
   "#;
    tmp.add_source("A", content).unwrap();

    tmp.add_contract(
        "modules/B",
        r"
    pragma solidity ^0.8.10;
    contract B {}
   ",
    )
    .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("A").is_some());
    assert!(compiled.find_first("B").is_some());

    let compiled = tmp.compile().unwrap();
    assert!(compiled.find_first("A").is_some());
    assert!(compiled.find_first("B").is_some());
    assert!(compiled.is_unchanged());

    // modify A.sol
    tmp.add_source("A", format!("{content}\n")).unwrap();
    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert!(compiled.find_first("A").is_some());
    assert!(compiled.find_first("B").is_some());
}

#[test]
fn can_recompile_with_lowercase_names() {
    let tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    tmp.add_source(
        "deployProxy.sol",
        r"
    pragma solidity =0.8.12;
    contract DeployProxy {}
   ",
    )
    .unwrap();

    let upgrade = r#"
    pragma solidity =0.8.12;
    import "./deployProxy.sol";
    import "./ProxyAdmin.sol";
    contract UpgradeProxy {}
   "#;
    tmp.add_source("upgradeProxy.sol", upgrade).unwrap();

    tmp.add_source(
        "ProxyAdmin.sol",
        r"
    pragma solidity =0.8.12;
    contract ProxyAdmin {}
   ",
    )
    .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("DeployProxy").is_some());
    assert!(compiled.find_first("UpgradeProxy").is_some());
    assert!(compiled.find_first("ProxyAdmin").is_some());

    let artifacts = tmp.artifacts_snapshot().unwrap();
    assert_eq!(artifacts.artifacts.as_ref().len(), 3);
    artifacts.assert_artifacts_essentials_present();

    let compiled = tmp.compile().unwrap();
    assert!(compiled.find_first("DeployProxy").is_some());
    assert!(compiled.find_first("UpgradeProxy").is_some());
    assert!(compiled.find_first("ProxyAdmin").is_some());
    assert!(compiled.is_unchanged());

    // modify upgradeProxy.sol
    tmp.add_source("upgradeProxy.sol", format!("{upgrade}\n")).unwrap();
    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert!(compiled.find_first("DeployProxy").is_some());
    assert!(compiled.find_first("UpgradeProxy").is_some());
    assert!(compiled.find_first("ProxyAdmin").is_some());

    let artifacts = tmp.artifacts_snapshot().unwrap();
    assert_eq!(artifacts.artifacts.as_ref().len(), 3);
    artifacts.assert_artifacts_essentials_present();
}

#[test]
fn can_recompile_unchanged_with_empty_files() {
    let tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    tmp.add_source(
        "A",
        r#"
    pragma solidity ^0.8.10;
    import "./B.sol";
    contract A {}
   "#,
    )
    .unwrap();

    tmp.add_source(
        "B",
        r#"
    pragma solidity ^0.8.10;
    import "./C.sol";
   "#,
    )
    .unwrap();

    let c = r"
    pragma solidity ^0.8.10;
    contract C {}
   ";
    tmp.add_source("C", c).unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("A").is_some());
    assert!(compiled.find_first("C").is_some());

    let compiled = tmp.compile().unwrap();
    assert!(compiled.find_first("A").is_some());
    assert!(compiled.find_first("C").is_some());
    assert!(compiled.is_unchanged());

    // modify C.sol
    tmp.add_source("C", format!("{c}\n")).unwrap();
    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert!(compiled.find_first("A").is_some());
    assert!(compiled.find_first("C").is_some());
}

#[test]
fn coverage_build_info_of_artifactless_file_stays_current() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.project_mut().build_info = true;
    // Without AST output, a file of free functions produces no artifacts.
    tmp.project_mut().settings.solc.output_selection = OutputSelection::default_output_selection();
    let free = tmp
        .add_source(
            "Free",
            "pragma solidity ^0.8.10; function free() pure returns (uint) { return 1; }",
        )
        .unwrap();
    // Its artifact keeps the first build info alive.
    let contract = tmp.add_source("C", "pragma solidity ^0.8.10; contract C {}").unwrap();
    tmp.compile().unwrap().assert_success();

    // A settings change leaves the file alone while it has no coverage map.
    tmp.project_mut().settings.solc.optimizer.runs = Some(1);
    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.output().sources.find_file(&free).is_none());

    let cache_path = tmp.project().cache_path().to_path_buf();
    let set_coverage_build_id = |id: Option<&str>| {
        let mut cache: serde_json::Value =
            serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        let entry = &mut cache["files"]["src/Free.sol"];
        match id {
            Some(id) => entry["coverageBuilds"] = serde_json::json!({ "default": id }),
            None => assert!(entry.get("coverageBuilds").is_none()),
        }
        fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
        cache["builds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    // A missing coverage build info recompiles the file once.
    set_coverage_build_id(Some("missing"));
    assert!(!tmp.compile().unwrap().is_unchanged());
    set_coverage_build_id(None);
    assert!(tmp.compile().unwrap().is_unchanged());

    // So does one under a profile that the file no longer selects, whose missing build info
    // otherwise fails every later read of the cached build infos.
    let mut cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    cache["files"]["src/Free.sol"]["coverageBuilds"] = serde_json::json!({ "coverage": "gone" });
    cache["builds"].as_array_mut().unwrap().push("gone".into());
    fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    assert!(!tmp.compile().unwrap().is_unchanged());
    assert!(tmp.compile().unwrap().is_unchanged());
    let [build_id] = <[_; 1]>::try_from(set_coverage_build_id(None)).unwrap();

    // Only the coverage reference keeps the build info now.
    fs::remove_file(contract).unwrap();
    set_coverage_build_id(Some(&build_id));
    assert!(tmp.compile().unwrap().is_unchanged());
    let build_info = tmp.paths().build_infos.join(&build_id).with_extension("json");
    assert!(build_info.is_file());

    // A settings change drops the profile's old coverage build info, also from the output of that
    // build.
    tmp.project_mut().settings.solc.optimizer.enabled = Some(true);
    let compiled = tmp.compile().unwrap();
    assert!(compiled.builds().all(|(id, _)| *id != build_id));
    set_coverage_build_id(None);
    assert!(!build_info.exists());
}

#[test]
fn new_instrumented_profile_recompiles_artifactless_files() {
    selecting_instrumented_profile_recompiles_artifactless_files(false, false);
}

#[test]
fn existing_instrumented_profile_recompiles_artifactless_files() {
    selecting_instrumented_profile_recompiles_artifactless_files(true, false);
}

#[test]
fn other_instrumented_profile_recompiles_artifactless_files() {
    selecting_instrumented_profile_recompiles_artifactless_files(true, true);
}

/// A file without artifacts that starts selecting an instrumented profile, which exists from the
/// first build when `existing` is set, compiles again to get its coverage map. With
/// `instrumented`, the file first has a map from the instrumented default profile.
fn selecting_instrumented_profile_recompiles_artifactless_files(
    existing: bool,
    instrumented: bool,
) {
    /// Records whether the free-function file reaches the compiler, and drops the Solar settings
    /// that solc rejects.
    #[derive(Debug)]
    struct SeesFree(Arc<AtomicBool>);

    impl Preprocessor<MultiCompiler> for SeesFree {
        fn preprocess(
            &self,
            _compiler: &MultiCompiler,
            input: &mut MultiCompilerInput,
            _paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _mocks: &mut HashSet<PathBuf>,
        ) -> foundry_compilers::error::Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            if input.input.sources.contains_key(Path::new("src/Free.sol")) {
                self.0.store(true, Ordering::Relaxed);
            }
            input.input.settings.solar = None;
            Ok(())
        }
    }

    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.project_mut().build_info = true;
    // Without AST output, a file of free functions produces no artifacts.
    tmp.project_mut().settings.solc.output_selection = OutputSelection::default_output_selection();
    if instrumented {
        tmp.project_mut().settings.solc.settings.solar =
            Some(SolarSettings { unstable: vec!["instrument-coverage".into()] });
    }
    let free = tmp
        .add_source(
            "Free",
            "pragma solidity ^0.8.10; function free() pure returns (uint) { return 1; }",
        )
        .unwrap();
    tmp.add_source("C", "pragma solidity ^0.8.10; contract C {}").unwrap();
    let mut coverage = tmp.project().settings.clone();
    coverage.solc.optimizer.enabled = Some(true);
    coverage.solc.optimizer.runs = Some(10000);
    coverage.solc.settings.solar =
        Some(SolarSettings { unstable: vec!["instrument-coverage".into()] });
    if existing {
        tmp.project_mut().additional_settings.insert("coverage".to_string(), coverage.clone());
    }
    let compiles_free = |tmp: &TempProject<MultiCompiler>| {
        let seen = Arc::new(AtomicBool::new(false));
        ProjectCompiler::new(tmp.project())
            .unwrap()
            .with_preprocessor(SeesFree(seen.clone()))
            .compile()
            .unwrap()
            .assert_success();
        seen.load(Ordering::Relaxed)
    };
    assert!(compiles_free(&tmp));
    // Solc emits no coverage map, so give the file one from the default profile's build.
    let cache_path = tmp.project().cache_path().to_path_buf();
    let mut cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    cache["files"]["src/Free.sol"]["coverageBuilds"] =
        serde_json::json!({ "default": cache["builds"][0] });
    fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    assert!(!compiles_free(&tmp));

    // An instrumented profile that the file selects gives it a coverage map.
    tmp.project_mut().additional_settings.insert("coverage".to_string(), coverage);
    tmp.project_mut().restrictions.insert(
        free,
        RestrictionsWithVersion {
            restrictions: MultiCompilerRestrictions {
                solc: SolcRestrictions {
                    optimizer_runs: Restriction { min: Some(10000), ..Default::default() },
                    ..Default::default()
                },
                ..Default::default()
            },
            version: None,
            compiler: None,
        },
    );
    assert!(compiles_free(&tmp));
}

#[test]
fn coverage_build_info_outside_compilation_survives() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.project_mut().build_info = true;
    // Without AST output, a file of free functions produces no artifacts.
    tmp.project_mut().settings.solc.output_selection = OutputSelection::default_output_selection();
    let a = tmp.add_source("A", "pragma solidity ^0.8.10; function a() pure {}").unwrap();
    tmp.add_source("B", "pragma solidity ^0.8.10; function b() pure {}").unwrap();
    // Its artifact keeps the first build info alive.
    let contract = tmp.add_source("C", "pragma solidity ^0.8.10; contract C {}").unwrap();
    tmp.compile().unwrap().assert_success();

    let cache_path = tmp.project().cache_path().to_path_buf();
    let edit_cache = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut cache: serde_json::Value =
            serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        edit(&mut cache);
        fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
        cache
    };

    // Only B's coverage reference keeps the build info now.
    let build_id = edit_cache(&|cache| {
        cache["files"]["src/B.sol"]["coverageBuilds"] =
            serde_json::json!({ "default": cache["builds"][0] });
    })["builds"][0]
        .clone();
    fs::remove_file(contract).unwrap();
    assert!(tmp.compile().unwrap().is_unchanged());

    // A's coverage build info is gone, so no cached build info can be read.
    edit_cache(&|cache| {
        cache["builds"].as_array_mut().unwrap().push("gone".into());
        cache["files"]["src/A.sol"]["coverageBuilds"] = serde_json::json!({ "default": "gone" });
    });
    tmp.project().compile_file(a).unwrap().assert_success();
    let cache = edit_cache(&|_| {});
    assert!(cache["files"]["src/A.sol"].get("coverageBuilds").is_none());
    assert_eq!(cache["files"]["src/B.sol"]["coverageBuilds"]["default"], build_id);
    let build_info = tmp.paths().build_infos.join(build_id.as_str().unwrap());
    assert!(build_info.with_extension("json").is_file());
}

#[test]
fn can_emit_empty_artifacts() {
    let tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    let top_level = tmp
        .add_source(
            "top_level",
            r"
    function test() {}
   ",
        )
        .unwrap();

    tmp.add_source(
        "Contract",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity 0.8.10;

import "./top_level.sol";

contract Contract {
    function a() public{
        test();
    }
}
   "#,
    )
    .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Contract").is_some());
    assert!(compiled.find_first("top_level").is_some());
    let mut artifacts = tmp.artifacts_snapshot().unwrap();

    assert_eq!(artifacts.artifacts.as_ref().len(), 2);

    let mut top_level = artifacts.artifacts.as_mut().remove(&top_level).unwrap();

    assert_eq!(top_level.len(), 1);

    let artifact = top_level.remove("top_level").unwrap().remove(0);
    assert!(artifact.artifact.ast.is_some());

    // recompile
    let compiled = tmp.compile().unwrap();
    assert!(compiled.is_unchanged());

    // modify standalone file

    tmp.add_source(
        "top_level",
        r"
    error MyError();
    function test() {}
   ",
    )
    .unwrap();
    let compiled = tmp.compile().unwrap();
    assert!(!compiled.is_unchanged());
}

#[test]
fn can_detect_contract_def_source_files() {
    let tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    let mylib = tmp
        .add_source(
            "MyLib",
            r"
        pragma solidity 0.8.10;
        library MyLib {
        }
   ",
        )
        .unwrap();

    let myinterface = tmp
        .add_source(
            "MyInterface",
            r"
        pragma solidity 0.8.10;
        interface MyInterface {}
   ",
        )
        .unwrap();

    let mycontract = tmp
        .add_source(
            "MyContract",
            r"
        pragma solidity 0.8.10;
        contract MyContract {}
   ",
        )
        .unwrap();

    let myabstract_contract = tmp
        .add_source(
            "MyAbstractContract",
            r"
        pragma solidity 0.8.10;
        contract MyAbstractContract {}
   ",
        )
        .unwrap();

    let myerr = tmp
        .add_source(
            "MyError",
            r"
        pragma solidity 0.8.10;
       error MyError();
   ",
        )
        .unwrap();

    let myfunc = tmp
        .add_source(
            "MyFunction",
            r"
        pragma solidity 0.8.10;
        function abc(){}
   ",
        )
        .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    let mut sources = compiled.into_output().sources;
    let myfunc = sources.remove_by_path(&myfunc).unwrap();
    assert!(!myfunc.contains_contract_definition());

    let myerr = sources.remove_by_path(&myerr).unwrap();
    assert!(!myerr.contains_contract_definition());

    let mylib = sources.remove_by_path(&mylib).unwrap();
    assert!(mylib.contains_contract_definition());

    let myabstract_contract = sources.remove_by_path(&myabstract_contract).unwrap();
    assert!(myabstract_contract.contains_contract_definition());

    let myinterface = sources.remove_by_path(&myinterface).unwrap();
    assert!(myinterface.contains_contract_definition());

    let mycontract = sources.remove_by_path(&mycontract).unwrap();
    assert!(mycontract.contains_contract_definition());
}

#[test]
fn can_compile_sparse_with_link_references() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();

    tmp.add_source(
        "ATest.t.sol",
        r#"
    pragma solidity =0.8.12;
    import {MyLib} from "./mylib.sol";
    contract ATest {
      function test_mylib() public returns (uint256) {
         return MyLib.doStuff();
      }
    }
   "#,
    )
    .unwrap();

    let my_lib_path = tmp
        .add_source(
            "mylib.sol",
            r"
    pragma solidity =0.8.12;
    library MyLib {
       function doStuff() external pure returns (uint256) {return 1337;}
    }
   ",
        )
        .unwrap();

    tmp.project_mut().sparse_output = Some(Box::<TestFileFilter>::default());
    let mut compiled = tmp.compile().unwrap();
    compiled.assert_success();

    let mut output = compiled.clone().into_output();

    assert!(compiled.find_first("ATest").is_some());
    assert!(compiled.find_first("MyLib").is_some());
    let lib = compiled.remove_first("MyLib").unwrap();
    assert!(lib.bytecode.is_some());
    let lib = compiled.remove_first("MyLib");
    assert!(lib.is_none());

    let mut dup = output.clone();
    let lib = dup.remove_first("MyLib");
    assert!(lib.is_some());
    let lib = dup.remove_first("MyLib");
    assert!(lib.is_none());

    dup = output.clone();
    let lib = dup.remove(&my_lib_path, "MyLib");
    assert!(lib.is_some());
    let lib = dup.remove(&my_lib_path, "MyLib");
    assert!(lib.is_none());

    #[cfg(not(windows))]
    let info = ContractInfo::new(&format!("{}:{}", my_lib_path.display(), "MyLib"));
    #[cfg(windows)]
    let info = {
        use path_slash::PathBufExt;
        ContractInfo {
            path: Some(my_lib_path.to_slash_lossy().to_string()),
            name: "MyLib".to_string(),
        }
    };
    let lib = output.remove_contract(&info);
    assert!(lib.is_some());
    let lib = output.remove_contract(&info);
    assert!(lib.is_none());
}

#[test]
fn can_sanitize_bytecode_hash() {
    let mut tmp = TempProject::<MultiCompiler>::dapptools().unwrap();
    tmp.project_mut().settings.solc.metadata = Some(BytecodeHash::Ipfs.into());

    tmp.add_source(
        "A",
        r"
    pragma solidity =0.5.17;
    contract A {}
   ",
    )
    .unwrap();

    let compiled = tmp.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("A").is_some());
}

// https://github.com/foundry-rs/foundry/issues/5307
#[test]
fn can_create_standard_json_input_with_external_file() {
    // File structure:
    // .
    // ├── verif
    // │   └── src
    // │       └── Counter.sol
    // └── remapped
    //     ├── Child.sol
    //     └── Parent.sol

    let dir = tempfile::tempdir().unwrap();
    let verif_dir = utils::canonicalize(dir.path()).unwrap().join("verif");
    let remapped_dir = utils::canonicalize(dir.path()).unwrap().join("remapped");
    fs::create_dir_all(verif_dir.join("src")).unwrap();
    fs::create_dir(&remapped_dir).unwrap();

    let mut verif_project = ProjectBuilder::<SolcCompiler>::new(Default::default())
        .paths(ProjectPathsConfig::dapptools(&verif_dir).unwrap())
        .build(Default::default())
        .unwrap();

    verif_project.paths.remappings.push(Remapping {
        context: None,
        name: "@remapped/".into(),
        path: "../remapped/".into(),
    });
    verif_project.paths.allowed_paths.insert(remapped_dir.clone());

    fs::write(remapped_dir.join("Parent.sol"), "pragma solidity >=0.8.0; import './Child.sol';")
        .unwrap();
    fs::write(remapped_dir.join("Child.sol"), "pragma solidity >=0.8.0;").unwrap();
    fs::write(
        verif_dir.join("src/Counter.sol"),
        "pragma solidity >=0.8.0; import '@remapped/Parent.sol'; contract Counter {}",
    )
    .unwrap();

    // solc compiles using the host file system; therefore, this setup is considered valid
    let compiled = verif_project.compile().unwrap();
    compiled.assert_success();

    // can create project root based paths
    let std_json = verif_project.standard_json_input(&verif_dir.join("src/Counter.sol")).unwrap();
    assert_eq!(
        std_json.sources.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(),
        vec![
            PathBuf::from("src/Counter.sol"),
            PathBuf::from("../remapped/Parent.sol"),
            PathBuf::from("../remapped/Child.sol")
        ]
    );

    let solc = Solc::find_or_install(&Version::new(0, 8, 27)).unwrap();

    // can compile using the created json
    let compiler_errors = solc
        .compile(&std_json)
        .unwrap()
        .errors
        .into_iter()
        .filter_map(|e| e.severity.is_error().then_some(e.message))
        .collect::<Vec<_>>();
    assert!(compiler_errors.is_empty(), "{compiler_errors:?}");
}

#[test]
fn can_compile_std_json_input() {
    let tmp = TempProject::<MultiCompiler>::dapptools_init().unwrap();
    tmp.assert_no_errors();
    let source = tmp.list_source_files().into_iter().find(|p| p.ends_with("Dapp.t.sol")).unwrap();
    let input = tmp.project().standard_json_input(&source).unwrap();

    assert!(input.settings.remappings.contains(&"ds-test/=lib/ds-test/src/".parse().unwrap()));
    let input: SolcInput = input.into();
    assert!(input.sources.contains_key(Path::new("lib/ds-test/src/test.sol")));

    // should be installed
    if let Ok(solc) = Solc::find_or_install(&Version::new(0, 8, 28)) {
        let out = solc.compile(&input).unwrap();
        assert!(out.errors.is_empty());
        assert!(out.sources.contains_key("lib/ds-test/src/test.sol"));
    }
}

// This test is exclusive to unix because creating a symlink is a privileged action on windows.
// https://doc.rust-lang.org/std/os/windows/fs/fn.symlink_dir.html#limitations
#[test]
#[cfg(unix)]
fn can_create_standard_json_input_with_symlink() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let dependency = TempProject::<MultiCompiler>::dapptools().unwrap();

    // File structure:
    //
    // project
    // ├── node_modules
    // │   └── dependency -> symlink to actual 'dependency' directory
    // └── src
    //     └── A.sol
    //
    // dependency
    // └── src
    //     ├── B.sol
    //     └── C.sol

    fs::create_dir(project.root().join("node_modules")).unwrap();

    std::os::unix::fs::symlink(dependency.root(), project.root().join("node_modules/dependency"))
        .unwrap();
    project.project_mut().paths.remappings.push(Remapping {
        context: None,
        name: "@dependency/".into(),
        path: "node_modules/dependency/".into(),
    });

    project
        .add_source(
            "A",
            r"pragma solidity >=0.8.0; import '@dependency/src/B.sol'; contract A is B {}",
        )
        .unwrap();
    dependency
        .add_source("B", r"pragma solidity >=0.8.0; import './C.sol'; contract B is C {}")
        .unwrap();
    dependency.add_source("C", r"pragma solidity >=0.8.0; contract C {}").unwrap();

    // solc compiles using the host file system; therefore, this setup is considered valid
    project.assert_no_errors();

    // can create project root based paths
    let std_json =
        project.project().standard_json_input(&project.sources_path().join("A.sol")).unwrap();
    assert_eq!(
        std_json.sources.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(),
        vec![
            PathBuf::from("src/A.sol"),
            PathBuf::from("node_modules/dependency/src/B.sol"),
            PathBuf::from("node_modules/dependency/src/C.sol")
        ]
    );

    let solc = Solc::find_or_install(&Version::new(0, 8, 28)).unwrap();

    // can compile using the created json
    let compiler_errors = solc
        .compile(&std_json)
        .unwrap()
        .errors
        .into_iter()
        .filter_map(|e| e.severity.is_error().then_some(e.message))
        .collect::<Vec<_>>();
    assert!(compiler_errors.is_empty(), "{compiler_errors:?}");
}

#[test]
fn can_compile_model_checker_sample() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/model-checker-sample");
    let paths = ProjectPathsConfig::builder().sources(root);

    let mut project = TempProject::<MultiCompiler, ConfigurableArtifacts>::new(paths).unwrap();
    project.project_mut().settings.solc.settings.model_checker = Some(ModelCheckerSettings {
        engine: Some(CHC),
        timeout: Some(10000),
        ..Default::default()
    });
    let compiled = project.compile().unwrap();

    assert!(compiled.find_first("Assert").is_some());
    compiled.assert_success();
    assert!(compiled.has_compiler_warnings());
}

#[test]
fn test_compiler_severity_filter() {
    fn gen_test_data_warning_path() -> ProjectPathsConfig {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/test-contract-warnings");

        ProjectPathsConfig::builder().sources(root).build().unwrap()
    }

    let project = Project::builder()
        .no_artifacts()
        .paths(gen_test_data_warning_path())
        .ephemeral()
        .build(Default::default())
        .unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.has_compiler_warnings());
    compiled.assert_success();

    let project = Project::builder()
        .no_artifacts()
        .paths(gen_test_data_warning_path())
        .ephemeral()
        .set_compiler_severity_filter(foundry_compilers_artifacts::Severity::Warning)
        .build(Default::default())
        .unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.has_compiler_warnings());
    assert!(compiled.has_compiler_errors());
}

fn gen_test_data_licensing_warning() -> ProjectPathsConfig {
    let root = canonicalize(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-data/test-contract-warnings/LicenseWarning.sol"),
    )
    .unwrap();

    ProjectPathsConfig::builder().sources(root).build().unwrap()
}

fn compile_project_with_options(
    severity_filter: Option<foundry_compilers_artifacts::Severity>,
    ignore_paths: Option<Vec<PathBuf>>,
    ignore_error_code: Option<u64>,
    ignore_error_codes_from: Option<Vec<(PathBuf, Vec<u64>)>>,
) -> ProjectCompileOutput<MultiCompiler> {
    let mut builder =
        Project::builder().no_artifacts().paths(gen_test_data_licensing_warning()).ephemeral();

    if let Some(paths) = ignore_paths {
        builder = builder.ignore_paths(paths);
    }
    if let Some(code) = ignore_error_code {
        builder = builder.ignore_error_code(code);
    }
    if let Some(severity) = severity_filter {
        builder = builder.set_compiler_severity_filter(severity);
    }
    if let Some(pairs) = ignore_error_codes_from {
        builder = builder.ignore_error_codes_from(pairs);
    }

    let project = builder.build(Default::default()).unwrap();
    project.compile().unwrap()
}

#[test]
fn test_compiler_ignored_file_paths() {
    let compiled = compile_project_with_options(None, None, None, None);
    // no ignored paths set, so the warning should be present
    assert!(compiled.has_compiler_warnings());
    compiled.assert_success();

    let testdata =
        canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data")).unwrap();
    let compiled = compile_project_with_options(
        Some(foundry_compilers_artifacts::Severity::Warning),
        Some(vec![testdata]),
        None,
        None,
    );

    // ignored paths set, so the warning shouldnt be present
    assert!(!compiled.has_compiler_warnings());
    compiled.assert_success();
}

#[test]
fn test_compiler_ignored_error_codes_from() {
    let missing_license_error_code = 1878;

    // no ignored_error_codes_from set, warning should be present
    let compiled = compile_project_with_options(None, None, None, None);
    assert!(compiled.has_compiler_warnings());

    let testdata =
        canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data")).unwrap();

    // matching prefix and wrong error code, warning should be present
    let compiled =
        compile_project_with_options(None, None, None, Some(vec![(testdata.clone(), vec![9999])]));
    assert!(compiled.has_compiler_warnings());

    // non-matching prefix and correct error code, warning should be present
    let compiled = compile_project_with_options(
        None,
        None,
        None,
        Some(vec![(PathBuf::from("nonexistent"), vec![missing_license_error_code])]),
    );
    assert!(compiled.has_compiler_warnings());

    // matching prefix and matching error code, warning shouldn't be present
    let compiled = compile_project_with_options(
        None,
        None,
        None,
        Some(vec![(testdata, vec![missing_license_error_code])]),
    );
    assert!(!compiled.has_compiler_warnings());
    compiled.assert_success();
}

#[test]
fn test_compiler_severity_filter_and_ignored_error_codes() {
    let missing_license_error_code = 1878;

    let compiled = compile_project_with_options(None, None, None, None);
    assert!(compiled.has_compiler_warnings());

    let compiled = compile_project_with_options(None, None, Some(missing_license_error_code), None);
    assert!(!compiled.has_compiler_warnings());
    compiled.assert_success();

    let compiled = compile_project_with_options(
        Some(foundry_compilers_artifacts::Severity::Warning),
        None,
        Some(missing_license_error_code),
        None,
    );
    assert!(!compiled.has_compiler_warnings());
    compiled.assert_success();
}

fn remove_solc_if_exists(version: &Version) {
    if Solc::find_svm_installed_version(version).unwrap().is_some() {
        svm::remove_version(version).expect("failed to remove version")
    }
}

#[test]
fn can_install_solc_and_compile_version() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let version = Version::new(0, 8, 10);

    project
        .add_source(
            "Contract",
            format!(
                r#"
pragma solidity {version};
contract Contract {{ }}
"#
            ),
        )
        .unwrap();

    remove_solc_if_exists(&version);

    let compiled = project.compile().unwrap();
    compiled.assert_success();
}

#[tokio::test(flavor = "multi_thread")]
async fn can_install_solc_and_compile_std_json_input_async() {
    let tmp = TempProject::<MultiCompiler>::dapptools_init().unwrap();
    tmp.assert_no_errors();
    let source = tmp.list_source_files().into_iter().find(|p| p.ends_with("Dapp.t.sol")).unwrap();
    let input = tmp.project().standard_json_input(&source).unwrap();
    let solc = Solc::find_or_install(&Version::new(0, 8, 27)).unwrap();

    assert!(input.settings.remappings.contains(&"ds-test/=lib/ds-test/src/".parse().unwrap()));
    let input: SolcInput = input.into();
    assert!(input.sources.contains_key(Path::new("lib/ds-test/src/test.sol")));

    let out = solc.async_compile(&input).await.unwrap();
    assert!(!out.has_error());
    assert!(out.sources.contains_key("lib/ds-test/src/test.sol"));
}

#[test]
fn can_purge_obsolete_artifacts() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.10");
    project
        .add_source(
            "Contract",
            r"
    pragma solidity >=0.8.10;

   contract Contract {
        function xyz() public {
        }
   }
   ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert_eq!(compiled.into_artifacts().count(), 1);

    project.set_solc("0.8.13");

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert_eq!(compiled.into_artifacts().count(), 1);
}

#[test]
fn can_parse_notice() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.project_mut().artifacts.additional_values.userdoc = true;
    project.project_mut().settings.solc.settings = project.project_mut().artifacts.solc_settings();

    let contract = r"
    pragma solidity $VERSION;

   contract Contract {
      string greeting;

        /**
         * @notice hello
         */
         constructor(string memory _greeting) public {
            greeting = _greeting;
        }

        /**
         * @notice hello
         */
        function xyz() public {
        }

        /// @notice hello
        function abc() public {
        }
   }
   ";
    project.add_source("Contract", contract.replace("$VERSION", "=0.5.17")).unwrap();

    let mut compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert!(compiled.find_first("Contract").is_some());
    let userdoc = compiled.remove_first("Contract").unwrap().userdoc;

    assert_eq!(
        userdoc,
        Some(UserDoc {
            version: None,
            kind: None,
            methods: BTreeMap::from([
                ("abc()".to_string(), UserDocNotice::Notice { notice: "hello".to_string() }),
                ("xyz()".to_string(), UserDocNotice::Notice { notice: "hello".to_string() }),
                ("constructor".to_string(), UserDocNotice::Constructor("hello".to_string())),
            ]),
            events: BTreeMap::new(),
            errors: BTreeMap::new(),
            notice: None
        })
    );

    project.add_source("Contract", contract.replace("$VERSION", "^0.8.10")).unwrap();

    let mut compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
    assert!(compiled.find_first("Contract").is_some());
    let userdoc = compiled.remove_first("Contract").unwrap().userdoc;

    assert_eq!(
        userdoc,
        Some(UserDoc {
            version: Some(1),
            kind: Some("user".to_string()),
            methods: BTreeMap::from([
                ("abc()".to_string(), UserDocNotice::Notice { notice: "hello".to_string() }),
                ("xyz()".to_string(), UserDocNotice::Notice { notice: "hello".to_string() }),
                ("constructor".to_string(), UserDocNotice::Notice { notice: "hello".to_string() }),
            ]),
            events: BTreeMap::new(),
            errors: BTreeMap::new(),
            notice: None
        })
    );
}

#[test]
fn can_parse_doc() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.project_mut().artifacts.additional_values.userdoc = true;
    project.project_mut().artifacts.additional_values.devdoc = true;
    project.project_mut().settings.solc.settings = project.project_mut().artifacts.solc_settings();

    let contract = r"
// SPDX-License-Identifier: GPL-3.0-only
pragma solidity 0.8.17;

/// @title Not an ERC20.
/// @author Notadev
/// @notice Do not use this.
/// @dev This is not an ERC20 implementation.
/// @custom:experimental This is an experimental contract.
interface INotERC20 {
    /// @notice Transfer tokens.
    /// @dev Transfer `amount` tokens to account `to`.
    /// @param to Target account.
    /// @param amount Transfer amount.
    /// @return A boolean value indicating whether the operation succeeded.
    function transfer(address to, uint256 amount) external returns (bool);

    /// @notice Transfer some tokens.
    /// @dev Emitted when transfer.
    /// @param from Source account.
    /// @param to Target account.
    /// @param value Transfer amount.
    event Transfer(address indexed from, address indexed to, uint256 value);

    /// @notice Insufficient balance for transfer.
    /// @dev Needed `required` but only `available` available.
    /// @param available Balance available.
    /// @param required Requested amount to transfer.
    error InsufficientBalance(uint256 available, uint256 required);
}

contract NotERC20 is INotERC20 {
    /// @inheritdoc INotERC20
    function transfer(address to, uint256 amount) external returns (bool) {
        return false;
    }
}
    ";
    project.add_source("Contract", contract).unwrap();

    let mut compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());

    assert!(compiled.find_first("INotERC20").is_some());
    let contract = compiled.remove_first("INotERC20").unwrap();
    assert_eq!(
        contract.userdoc,
        Some(UserDoc {
            version: Some(1),
            kind: Some("user".to_string()),
            notice: Some("Do not use this.".to_string()),
            methods: BTreeMap::from([(
                "transfer(address,uint256)".to_string(),
                UserDocNotice::Notice { notice: "Transfer tokens.".to_string() }
            ),]),
            events: BTreeMap::from([(
                "Transfer(address,address,uint256)".to_string(),
                UserDocNotice::Notice { notice: "Transfer some tokens.".to_string() }
            ),]),
            errors: BTreeMap::from([(
                "InsufficientBalance(uint256,uint256)".to_string(),
                vec![UserDocNotice::Notice {
                    notice: "Insufficient balance for transfer.".to_string()
                }]
            ),]),
        })
    );
    assert_eq!(
        contract.devdoc,
        Some(DevDoc {
            version: Some(1),
            kind: Some("dev".to_string()),
            author: Some("Notadev".to_string()),
            details: Some("This is not an ERC20 implementation.".to_string()),
            custom_experimental: Some("This is an experimental contract.".to_string()),
            methods: BTreeMap::from([(
                "transfer(address,uint256)".to_string(),
                MethodDoc {
                    details: Some("Transfer `amount` tokens to account `to`.".to_string()),
                    params: BTreeMap::from([
                        ("to".to_string(), "Target account.".to_string()),
                        ("amount".to_string(), "Transfer amount.".to_string())
                    ]),
                    returns: BTreeMap::from([(
                        "_0".to_string(),
                        "A boolean value indicating whether the operation succeeded.".to_string()
                    ),])
                }
            ),]),
            events: BTreeMap::from([(
                "Transfer(address,address,uint256)".to_string(),
                EventDoc {
                    details: Some("Emitted when transfer.".to_string()),
                    params: BTreeMap::from([
                        ("from".to_string(), "Source account.".to_string()),
                        ("to".to_string(), "Target account.".to_string()),
                        ("value".to_string(), "Transfer amount.".to_string()),
                    ]),
                }
            ),]),
            errors: BTreeMap::from([(
                "InsufficientBalance(uint256,uint256)".to_string(),
                vec![ErrorDoc {
                    details: Some("Needed `required` but only `available` available.".to_string()),
                    params: BTreeMap::from([
                        ("available".to_string(), "Balance available.".to_string()),
                        ("required".to_string(), "Requested amount to transfer.".to_string())
                    ]),
                }]
            ),]),
            title: Some("Not an ERC20.".to_string())
        })
    );

    assert!(compiled.find_first("NotERC20").is_some());
    let contract = compiled.remove_first("NotERC20").unwrap();
    assert_eq!(
        contract.userdoc,
        Some(UserDoc {
            version: Some(1),
            kind: Some("user".to_string()),
            notice: None,
            methods: BTreeMap::from([(
                "transfer(address,uint256)".to_string(),
                UserDocNotice::Notice { notice: "Transfer tokens.".to_string() }
            ),]),
            events: BTreeMap::from([(
                "Transfer(address,address,uint256)".to_string(),
                UserDocNotice::Notice { notice: "Transfer some tokens.".to_string() }
            ),]),
            errors: BTreeMap::from([(
                "InsufficientBalance(uint256,uint256)".to_string(),
                vec![UserDocNotice::Notice {
                    notice: "Insufficient balance for transfer.".to_string()
                }]
            ),]),
        })
    );
    assert_eq!(
        contract.devdoc,
        Some(DevDoc {
            version: Some(1),
            kind: Some("dev".to_string()),
            author: None,
            details: None,
            custom_experimental: None,
            methods: BTreeMap::from([(
                "transfer(address,uint256)".to_string(),
                MethodDoc {
                    details: Some("Transfer `amount` tokens to account `to`.".to_string()),
                    params: BTreeMap::from([
                        ("to".to_string(), "Target account.".to_string()),
                        ("amount".to_string(), "Transfer amount.".to_string())
                    ]),
                    returns: BTreeMap::from([(
                        "_0".to_string(),
                        "A boolean value indicating whether the operation succeeded.".to_string()
                    ),])
                }
            ),]),
            events: BTreeMap::new(),
            errors: BTreeMap::from([(
                "InsufficientBalance(uint256,uint256)".to_string(),
                vec![ErrorDoc {
                    details: Some("Needed `required` but only `available` available.".to_string()),
                    params: BTreeMap::from([
                        ("available".to_string(), "Balance available.".to_string()),
                        ("required".to_string(), "Requested amount to transfer.".to_string())
                    ]),
                }]
            ),]),
            title: None
        })
    );
}

#[test]
fn test_relative_cache_entries() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let _a = project
        .add_source(
            "A",
            r"
pragma solidity ^0.8.10;
contract A { }
",
        )
        .unwrap();
    let _b = project
        .add_source(
            "B",
            r"
pragma solidity ^0.8.10;
contract B { }
",
        )
        .unwrap();
    let _c = project
        .add_source(
            "C",
            r"
pragma solidity ^0.8.10;
contract C { }
",
        )
        .unwrap();
    let _d = project
        .add_source(
            "D",
            r"
pragma solidity ^0.8.10;
contract D { }
",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();

    let entries = vec![
        PathBuf::from("src/A.sol"),
        PathBuf::from("src/B.sol"),
        PathBuf::from("src/C.sol"),
        PathBuf::from("src/D.sol"),
    ];
    assert_eq!(entries, cache.files.keys().cloned().collect::<Vec<_>>());

    let cache = CompilerCache::<SolcSettings>::read_joined(project.paths()).unwrap();

    assert_eq!(
        entries.into_iter().map(|p| project.root().join(p)).collect::<Vec<_>>(),
        cache.files.keys().cloned().collect::<Vec<_>>()
    );
}

#[test]
fn test_failure_after_removing_file() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project
        .add_source(
            "A",
            r#"
pragma solidity ^0.8.10;
import "./B.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r#"
pragma solidity ^0.8.10;
import "./C.sol";
contract B { }
"#,
        )
        .unwrap();

    let c = project
        .add_source(
            "C",
            r"
pragma solidity ^0.8.10;
contract C { }
",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    fs::remove_file(c).unwrap();
    let compiled = project.compile().unwrap();
    assert!(compiled.has_compiler_errors());
}

#[test]
fn can_handle_conflicting_files() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "Greeter",
            r"
    pragma solidity ^0.8.10;

    contract Greeter {}
   ",
        )
        .unwrap();

    project
        .add_source(
            "tokens/Greeter",
            r"
    pragma solidity ^0.8.10;

    contract Greeter {}
   ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let artifacts = compiled.artifacts().count();
    assert_eq!(artifacts, 2);

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.is_unchanged());
    let artifacts = compiled.artifacts().count();
    assert_eq!(artifacts, 2);

    let cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();

    let mut source_files = cache.files.keys().cloned().collect::<Vec<_>>();
    source_files.sort_unstable();

    assert_eq!(
        source_files,
        vec![PathBuf::from("src/Greeter.sol"), PathBuf::from("src/tokens/Greeter.sol"),]
    );

    let mut artifacts = project.artifacts_snapshot().unwrap().artifacts;
    artifacts.strip_prefix_all(&project.paths().artifacts);

    assert_eq!(artifacts.len(), 2);
    let mut artifact_files = artifacts.artifact_files().map(|f| f.file.clone()).collect::<Vec<_>>();
    artifact_files.sort_unstable();

    assert_eq!(
        artifact_files,
        vec![
            PathBuf::from("Greeter.sol/Greeter.json"),
            PathBuf::from("tokens/Greeter.sol/Greeter.json"),
        ]
    );
}

// <https://github.com/foundry-rs/foundry/issues/2843>
#[test]
fn can_handle_conflicting_files_recompile() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A",
            r"
    pragma solidity ^0.8.10;

    contract A {
            function foo() public{}
    }
   ",
        )
        .unwrap();

    project
        .add_source(
            "inner/A",
            r"
    pragma solidity ^0.8.10;

    contract A {
            function bar() public{}
    }
   ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let artifacts = compiled.artifacts().count();
    assert_eq!(artifacts, 2);

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.is_unchanged());
    let artifacts = compiled.artifacts().count();
    assert_eq!(artifacts, 2);

    let cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();

    let mut source_files = cache.files.keys().cloned().collect::<Vec<_>>();
    source_files.sort_unstable();

    assert_eq!(source_files, vec![PathBuf::from("src/A.sol"), PathBuf::from("src/inner/A.sol"),]);

    let mut artifacts =
        project.artifacts_snapshot().unwrap().artifacts.into_stripped_file_prefixes(project.root());
    artifacts.strip_prefix_all(&project.paths().artifacts);

    assert_eq!(artifacts.len(), 2);
    let mut artifact_files = artifacts.artifact_files().map(|f| f.file.clone()).collect::<Vec<_>>();
    artifact_files.sort_unstable();

    let expected_files = vec![PathBuf::from("A.sol/A.json"), PathBuf::from("inner/A.sol/A.json")];
    assert_eq!(artifact_files, expected_files);

    // overwrite conflicting nested file, effectively changing it
    project
        .add_source(
            "inner/A",
            r"
    pragma solidity ^0.8.10;
    contract A {
    function bar() public{}
    function baz() public{}
    }
   ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let mut recompiled_artifacts =
        project.artifacts_snapshot().unwrap().artifacts.into_stripped_file_prefixes(project.root());
    recompiled_artifacts.strip_prefix_all(&project.paths().artifacts);

    assert_eq!(recompiled_artifacts.len(), 2);
    let mut artifact_files =
        recompiled_artifacts.artifact_files().map(|f| f.file.clone()).collect::<Vec<_>>();
    artifact_files.sort_unstable();
    assert_eq!(artifact_files, expected_files);

    // ensure that `a.sol/A.json` is unchanged
    let outer = artifacts.find("src/A.sol".as_ref(), "A").unwrap();
    let outer_recompiled = recompiled_artifacts.find("src/A.sol".as_ref(), "A").unwrap();
    assert_eq!(outer, outer_recompiled);

    let inner_recompiled = recompiled_artifacts.find("src/inner/A.sol".as_ref(), "A").unwrap();
    assert!(inner_recompiled.get_abi().unwrap().functions.contains_key("baz"));
}

// <https://github.com/foundry-rs/foundry/issues/2843>
#[test]
fn can_handle_conflicting_files_case_sensitive_recompile() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "a",
            r"
    pragma solidity ^0.8.10;

    contract A {
            function foo() public{}
    }
   ",
        )
        .unwrap();

    project
        .add_source(
            "inner/A",
            r"
    pragma solidity ^0.8.10;

    contract A {
            function bar() public{}
    }
   ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let artifacts = compiled.artifacts().count();
    assert_eq!(artifacts, 2);

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.is_unchanged());
    let artifacts = compiled.artifacts().count();
    assert_eq!(artifacts, 2);

    let cache = CompilerCache::<SolcSettings>::read(project.cache_path()).unwrap();

    let mut source_files = cache.files.keys().cloned().collect::<Vec<_>>();
    source_files.sort_unstable();

    assert_eq!(source_files, vec![PathBuf::from("src/a.sol"), PathBuf::from("src/inner/A.sol"),]);

    let mut artifacts =
        project.artifacts_snapshot().unwrap().artifacts.into_stripped_file_prefixes(project.root());
    artifacts.strip_prefix_all(&project.paths().artifacts);

    assert_eq!(artifacts.len(), 2);
    let mut artifact_files = artifacts.artifact_files().map(|f| f.file.clone()).collect::<Vec<_>>();
    artifact_files.sort_unstable();

    let expected_files = vec![PathBuf::from("a.sol/A.json"), PathBuf::from("inner/A.sol/A.json")];
    assert_eq!(artifact_files, expected_files);

    // overwrite conflicting nested file, effectively changing it
    project
        .add_source(
            "inner/A",
            r"
    pragma solidity ^0.8.10;
    contract A {
    function bar() public{}
    function baz() public{}
    }
   ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let mut recompiled_artifacts =
        project.artifacts_snapshot().unwrap().artifacts.into_stripped_file_prefixes(project.root());
    recompiled_artifacts.strip_prefix_all(&project.paths().artifacts);

    assert_eq!(recompiled_artifacts.len(), 2);
    let mut artifact_files =
        recompiled_artifacts.artifact_files().map(|f| f.file.clone()).collect::<Vec<_>>();
    artifact_files.sort_unstable();
    assert_eq!(artifact_files, expected_files);

    // ensure that `a.sol/A.json` is unchanged
    let outer = artifacts.find("src/a.sol".as_ref(), "A").unwrap();
    let outer_recompiled = recompiled_artifacts.find("src/a.sol".as_ref(), "A").unwrap();
    assert_eq!(outer, outer_recompiled);

    let inner_recompiled = recompiled_artifacts.find("src/inner/A.sol".as_ref(), "A").unwrap();
    assert!(inner_recompiled.get_abi().unwrap().functions.contains_key("baz"));
}

#[test]
fn can_checkout_repo() {
    let project = TempProject::checkout("transmissions11/solmate").unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    let _artifacts = project.artifacts_snapshot().unwrap();
}

#[test]
fn can_detect_config_changes() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let remapping = project.paths().libraries[0].join("remapping");
    project
        .paths_mut()
        .remappings
        .push(Remapping::from_str(&format!("remapping/={}/", remapping.display())).unwrap());

    project
        .add_source(
            "Foo",
            r#"
    pragma solidity ^0.8.10;
    import "remapping/Bar.sol";

    contract Foo {}
   "#,
        )
        .unwrap();
    project
        .add_lib(
            "remapping/Bar",
            r"
    pragma solidity ^0.8.10;

    contract Bar {}
    ",
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();

    let cache_before =
        CompilerCache::<MultiCompilerSettings>::read(&project.paths().cache).unwrap();
    assert_eq!(cache_before.files.len(), 2);

    // nothing to compile
    let compiled = project.compile().unwrap();
    assert!(compiled.is_unchanged());

    project.project_mut().settings.solc.settings.optimizer.enabled = Some(true);

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(!compiled.is_unchanged());

    let cache_after = CompilerCache::<MultiCompilerSettings>::read(&project.paths().cache).unwrap();
    assert_ne!(cache_before, cache_after);
}

#[test]
fn can_add_basic_contract_and_library() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let remapping = project.paths().libraries[0].join("remapping");
    project
        .paths_mut()
        .remappings
        .push(Remapping::from_str(&format!("remapping/={}/", remapping.display())).unwrap());

    let src = project.add_basic_source("Foo.sol", "^0.8.0").unwrap();

    let lib = project.add_basic_source("Bar", "^0.8.0").unwrap();

    let graph = Graph::<MultiCompilerParser>::resolve(project.paths()).unwrap();
    assert_eq!(graph.files().len(), 2);
    assert!(graph.files().contains_key(&src));
    assert!(graph.files().contains_key(&lib));

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Foo").is_some());
    assert!(compiled.find_first("Bar").is_some());
}

// <https://github.com/foundry-rs/foundry/issues/2706>
#[test]
fn can_handle_nested_absolute_imports() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let remapping = project.paths().libraries[0].join("myDepdendency");
    project
        .paths_mut()
        .remappings
        .push(Remapping::from_str(&format!("myDepdendency/={}/", remapping.display())).unwrap());

    project
        .add_lib(
            "myDepdendency/src/interfaces/IConfig.sol",
            r"
    pragma solidity ^0.8.10;

    interface IConfig {}
   ",
        )
        .unwrap();

    project
        .add_lib(
            "myDepdendency/src/Config.sol",
            r#"
    pragma solidity ^0.8.10;
    import "src/interfaces/IConfig.sol";

    contract Config {}
   "#,
        )
        .unwrap();

    project
        .add_source(
            "Greeter",
            r#"
    pragma solidity ^0.8.10;
    import "myDepdendency/src/Config.sol";

    contract Greeter {}
   "#,
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Greeter").is_some());
    assert!(compiled.find_first("Config").is_some());
    assert!(compiled.find_first("IConfig").is_some());
}

#[test]
fn can_handle_nested_test_absolute_imports() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "Contract.sol",
            r"
// SPDX-License-Identifier: UNLICENSED
pragma solidity =0.8.13;

library Library {
    function f(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}

contract Contract {
    uint256 c;

    constructor() {
        c = Library.f(1, 2);
    }
}
   ",
        )
        .unwrap();

    project
        .add_test(
            "Contract.t.sol",
            r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity =0.8.13;

import "src/Contract.sol";

contract ContractTest {
    function setUp() public {
    }

    function test() public {
        new Contract();
    }
}
   "#,
        )
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Contract").is_some());
}

// This is a repro and a regression test for https://github.com/foundry-rs/compilers/pull/45
#[test]
fn dirty_files_discovery() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "D.sol",
            r"
pragma solidity 0.8.23;
contract D {
    function foo() internal pure returns (uint256) {
        return 1;
    }
}
   ",
        )
        .unwrap();

    project
        .add_source("A.sol", "pragma solidity ^0.8.10; import './C.sol'; contract A is D {}")
        .unwrap();
    project
        .add_source("B.sol", "pragma solidity ^0.8.10; import './A.sol'; contract B is D {}")
        .unwrap();
    project
        .add_source("C.sol", "pragma solidity ^0.8.10; import './D.sol'; contract C is D {}")
        .unwrap();

    project.compile().unwrap();

    // Change D.sol so it becomes dirty
    project
        .add_source(
            "D.sol",
            r"
pragma solidity 0.8.23;
contract D {
    function foo() internal pure returns (uint256) {
        return 2;
    }
}
   ",
        )
        .unwrap();

    let output = project.compile().unwrap();

    // Check that all contracts were recompiled
    assert_eq!(output.compiled_artifacts().len(), 4);
}

#[test]
fn test_deterministic_metadata() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path();
    let orig_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/dapp-sample");
    copy_dir_all(&orig_root, tmp_dir.path()).unwrap();

    let compiler = MultiCompiler {
        solc: Some(SolcCompiler::Specific(
            Solc::find_svm_installed_version(&Version::new(0, 8, 18)).unwrap().unwrap(),
        )),
        vyper: None,
        restricted_solc: Vec::new(),
    };
    let paths = ProjectPathsConfig::builder().root(root).build().unwrap();
    let project = Project::builder().paths(paths).build(compiler).unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    let artifact = compiled.find_first("DappTest").unwrap();

    let bytecode = artifact.bytecode.as_ref().unwrap().bytes().unwrap().clone();
    let expected_bytecode = Bytes::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/dapp-test-bytecode.txt"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(bytecode, expected_bytecode);
}

#[test]
fn can_compile_vyper_with_cache() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path();
    let cache = root.join("cache").join(SOLIDITY_FILES_CACHE_FILENAME);

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let orig_root = manifest_dir.join("../../test-data/vyper-sample");
    copy_dir_all(&orig_root, tmp_dir.path()).unwrap();

    let paths = ProjectPathsConfig::builder()
        .cache(cache)
        .sources(root.join("src"))
        .artifacts(root.join("out"))
        .root(root)
        .build::<VyperLanguage>()
        .unwrap();

    let settings = VyperSettings {
        output_selection: OutputSelection::default_output_selection(),
        ..Default::default()
    };

    // first compile
    let project = ProjectBuilder::<Vyper>::new(Default::default())
        .settings(settings)
        .paths(paths)
        .build(VYPER.clone())
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Counter").is_some());
    compiled.assert_success();

    // cache is used when nothing to compile
    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Counter").is_some());
    assert!(compiled.is_unchanged());

    // deleted artifacts cause recompile even with cache
    std::fs::remove_dir_all(project.artifacts_path()).unwrap();
    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find_first("Counter").is_some());
    assert!(!compiled.is_unchanged());
}

#[test]
fn yul_remappings_ignored() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/yul-sample");
    // Add dummy remapping.
    let paths = ProjectPathsConfig::builder().sources(root.clone()).remapping(Remapping {
        context: None,
        name: "@openzeppelin".to_string(),
        path: root.to_string_lossy().to_string(),
    });
    let project = TempProject::<MultiCompiler, ConfigurableArtifacts>::new(paths).unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
}

#[test]
fn test_vyper_imports() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/vyper-imports");

    let paths = ProjectPathsConfig::builder()
        .sources(root.join("src"))
        .root(root)
        .build::<VyperLanguage>()
        .unwrap();

    let settings = VyperSettings {
        output_selection: OutputSelection::default_output_selection(),
        ..Default::default()
    };

    let project = ProjectBuilder::<Vyper>::new(Default::default())
        .settings(settings)
        .paths(paths)
        .no_artifacts()
        .build(VYPER.clone())
        .unwrap();

    project.compile().unwrap().assert_success();
}

#[test]
fn test_can_compile_multi() {
    let root =
        canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/multi-sample"))
            .unwrap();

    let paths = ProjectPathsConfig::builder()
        .sources(root.join("src"))
        .root(&root)
        .build::<MultiCompilerLanguage>()
        .unwrap();

    let settings = MultiCompilerSettings {
        vyper: VyperSettings {
            output_selection: OutputSelection::default_output_selection(),
            ..Default::default()
        },
        solc: Default::default(),
    };

    let compiler = MultiCompiler {
        solc: Some(SolcCompiler::default()),
        vyper: Some(VYPER.clone()),
        restricted_solc: Vec::new(),
    };

    let project = ProjectBuilder::<MultiCompiler>::new(Default::default())
        .settings(settings)
        .paths(paths)
        .no_artifacts()
        .build(compiler)
        .unwrap();

    let compiled = project.compile().unwrap();
    compiled.assert_success();
    assert!(compiled.find(&root.join("src/Counter.sol"), "Counter").is_some());
    assert!(compiled.find(&root.join("src/Counter.vy"), "Counter").is_some());
}

// This is a reproduction of https://github.com/foundry-rs/compilers/issues/47
#[test]
fn remapping_trailing_slash_issue47() {
    use std::sync::Arc;

    use foundry_compilers_artifacts::{EvmVersion, Source, Sources};

    let mut sources = Sources::new();
    sources.insert(
        PathBuf::from("./C.sol"),
        Source {
            content: Arc::new(r#"import "@project/D.sol"; contract C {}"#.to_string()),
            kind: Default::default(),
        },
    );
    sources.insert(
        PathBuf::from("./D.sol"),
        Source { content: Arc::new(r#"contract D {}"#.to_string()), kind: Default::default() },
    );

    let mut settings = Settings { evm_version: Some(EvmVersion::Byzantium), ..Default::default() };
    settings.remappings.push(Remapping {
        context: None,
        name: "@project".into(),
        path: ".".into(),
    });
    let input = SolcInput { language: SolcLanguage::Solidity, sources, settings };
    let compiler = Solc::find_or_install(&Version::new(0, 6, 8)).unwrap();
    let output = compiler.compile_exact(&input).unwrap();
    assert!(!output.has_error());
}

#[test]
fn test_settings_restrictions() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    // default EVM version is Paris, Cancun contract won't compile
    project.project_mut().settings.solc.evm_version = Some(EvmVersion::Paris);

    let common_path = project.add_source("Common.sol", "").unwrap();

    let cancun_path = project
        .add_source(
            "Cancun.sol",
            r#"
import "./Common.sol";

contract TransientContract {
    function lock()public {
        assembly {
            tstore(0, 1)
        }
    }
}"#,
        )
        .unwrap();

    let cancun_importer_path =
        project.add_source("CancunImporter.sol", "import \"./Cancun.sol\";").unwrap();
    let simple_path = project
        .add_source(
            "Simple.sol",
            r#"
import "./Common.sol";

contract SimpleContract {}
"#,
        )
        .unwrap();

    // Add config with Cancun enabled
    let mut cancun_settings = project.project().settings.clone();
    cancun_settings.solc.evm_version = Some(EvmVersion::Cancun);
    project.project_mut().additional_settings.insert("cancun".to_string(), cancun_settings);

    let cancun_restriction = RestrictionsWithVersion {
        restrictions: MultiCompilerRestrictions {
            solc: SolcRestrictions {
                evm_version: Restriction { min: Some(EvmVersion::Cancun), ..Default::default() },
                ..Default::default()
            },
            ..Default::default()
        },
        version: None,
        compiler: None,
    };

    // Restrict compiling Cancun contract to Cancun EVM version
    project.project_mut().restrictions.insert(cancun_path.clone(), cancun_restriction);

    let output = project.compile().unwrap();

    output.assert_success();

    let artifacts = output
        .artifact_ids()
        .map(|(id, _)| (id.profile, id.source))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    assert_eq!(
        artifacts,
        vec![
            ("cancun".to_string(), cancun_path),
            ("cancun".to_string(), cancun_importer_path),
            ("cancun".to_string(), common_path.clone()),
            ("default".to_string(), common_path),
            ("default".to_string(), simple_path),
        ]
    );
}

// <https://github.com/foundry-rs/foundry/issues/9876>
#[test]
fn can_flatten_top_level_event_declaration() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    let target = project
        .add_source(
            "A",
            r#"pragma solidity ^0.8.10;
import "./B.sol";
contract A { }
"#,
        )
        .unwrap();

    project
        .add_source(
            "B",
            r#"
event TestEvent();
"#,
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r"pragma solidity ^0.8.10;

// src/B.sol

event TestEvent();

// src/A.sol

contract A { }
"
        );
    });
}

/// Regression test for foundry-rs/foundry#11056 - verifies contains_ast() method
///
/// This test verifies that the OutputSelection::contains_ast() method correctly detects
/// when AST output is requested, which is used by the sparse output optimization to
/// skip optimization when AST is needed.
#[test]
fn test_output_selection_contains_ast() {
    // Default selection should not contain AST
    let default_selection = OutputSelection::default_output_selection();
    assert!(!default_selection.contains_ast(), "Default output selection should not contain AST");

    // AST selection should contain AST
    let ast_selection = OutputSelection::ast_output_selection();
    assert!(ast_selection.contains_ast(), "AST output selection should contain AST");

    // Complete selection (with *) should contain AST
    let complete_selection = OutputSelection::complete_output_selection();
    assert!(complete_selection.contains_ast(), "Complete output selection should contain AST");

    // Custom selection with AST in file-level output should contain AST
    let mut custom = OutputSelection::default_output_selection();
    custom.0.entry("*".to_string()).or_default().insert(String::new(), vec!["ast".to_string()]);
    assert!(custom.contains_ast(), "Custom selection with AST should contain AST");
}

/// Regression test for foundry-rs/foundry#11056
///
/// This test verifies that when AST output is requested, the sparse output
/// optimization is skipped (by returning early in sparse_sources), which keeps
/// the full output selection for all files instead of setting empty selection
/// for non-dirty files.
///
/// Without this fix, non-dirty files would have empty output selection, resulting
/// in no AST output for cached dependencies, causing AST node ID mismatches.
#[test]
fn sparse_output_preserves_selection_when_ast_requested() {
    let mut tmp = TempProject::<MultiCompiler>::new(ProjectPathsConfig::builder()).unwrap();

    // Create a test file and its dependency
    tmp.add_source(
        "Dep.sol",
        r#"
pragma solidity ^0.8.10;
contract Dep {
    uint256 public value;
}
"#,
    )
    .unwrap();

    tmp.add_source(
        "Test.t.sol",
        r#"
pragma solidity ^0.8.10;
import "./Dep.sol";
contract Test {
    Dep public dep;
    function test() public {
        dep = new Dep();
    }
}
"#,
    )
    .unwrap();

    // Enable AST output selection
    tmp.project_mut().update_output_selection(|selection| {
        selection
            .0
            .entry("*".to_string())
            .or_default()
            .insert(String::new(), vec!["ast".to_string()]);
    });

    // Enable sparse output
    tmp.project_mut().sparse_output = Some(Box::<TestFileFilter>::default());

    // Compile - both files should be compiled with AST output
    let compiled = tmp.compile().unwrap();
    compiled.assert_success();

    // Verify both contracts have AST output
    let artifacts = tmp.artifacts_snapshot().unwrap();

    let test_artifact = artifacts
        .artifacts
        .as_ref()
        .iter()
        .find(|(path, _)| path.ends_with("Test.t.sol"))
        .and_then(|(_, contracts)| contracts.get("Test"))
        .and_then(|versions| versions.first())
        .map(|a| &a.artifact);

    // The test file should always have AST (it's in the sparse filter)
    assert!(test_artifact.is_some_and(|a| a.ast.is_some()), "Test contract should have AST output");
}

#[test]
fn can_preprocess() {
    #[derive(Debug)]
    struct SimplePreprocessor(tempfile::NamedTempFile);

    impl Preprocessor<MultiCompiler> for SimplePreprocessor {
        fn preprocess(
            &self,
            _compiler: &MultiCompiler,
            input: &mut MultiCompilerInput,
            _paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            mocks: &mut HashSet<PathBuf>,
        ) -> foundry_compilers::error::Result<()> {
            let MultiCompilerInput::Solc(input) = input else {
                return Ok(());
            };
            for src in input.input.sources.values_mut() {
                src.content = src.content.replace("++", "--").into();
            }
            mocks.insert(self.0.path().to_path_buf());
            Ok(())
        }
    }

    let root =
        canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/preprocessor"))
            .unwrap();

    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.copy_project_from(&root).unwrap();
    let r = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(SimplePreprocessor(tempfile::NamedTempFile::new().unwrap()))
        .compile();

    let compiled = match r {
        Ok(compiled) => compiled,
        Err(e) => panic!("failed to compile: {e}"),
    };
    compiled.assert_success();
    assert!(!compiled.is_unchanged());
}

#[test]
fn preprocessor_version_invalidates_cache() {
    #[derive(Debug)]
    struct VersionedPreprocessor(u64);

    impl Preprocessor<MultiCompiler> for VersionedPreprocessor {
        fn cache_version(&self) -> u64 {
            self.0
        }

        fn preprocess(
            &self,
            _compiler: &MultiCompiler,
            _input: &mut MultiCompilerInput,
            _paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _mocks: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }
    }

    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.add_source("Contract.sol", "pragma solidity ^0.8.0; contract Contract {}").unwrap();

    let compile = |version| {
        ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(VersionedPreprocessor(version))
            .compile()
            .unwrap()
    };

    assert!(!compile(1).is_unchanged());
    assert!(compile(1).is_unchanged());
    assert!(!compile(2).is_unchanged());
    assert!(compile(2).is_unchanged());

    project.add_source("Added", "pragma solidity ^0.8.0; contract Added {}").unwrap();
    let output = compile(2);
    output.assert_success();
    assert_eq!(output.compiled_artifacts().artifact_files().count(), 2);
    assert!(compile(2).is_unchanged());
}

#[test]
fn build_context_maps_preprocessed_offsets() {
    const SOURCE: &str = "pragma solidity ^0.8.0;\ncontract First { function f() public pure returns (uint) { return 1; } }\ncontract Second {}\n";

    #[derive(Debug)]
    struct EditingPreprocessor;

    impl Preprocessor<MultiCompiler> for EditingPreprocessor {
        fn preprocess(
            &self,
            _: &MultiCompiler,
            _: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
        ) -> Result<()> {
            Ok(())
        }

        fn preprocess_with_dependencies(
            &self,
            _: &MultiCompiler,
            input: &mut MultiCompilerInput,
            _: &ProjectPathsConfig<MultiCompilerLanguage>,
            _: &mut HashSet<PathBuf>,
            state: &mut PreprocessorState,
            _: &[PathBuf],
        ) -> Result<()> {
            let MultiCompilerInput::Solc(input) = input else { return Ok(()) };
            let start = SOURCE.find("1;").unwrap();
            let updates = Updates::from([(
                PathBuf::from("test/Edited.sol"),
                BTreeSet::from([
                    (start, start + 1, "1 + 2 + 3".to_string()),
                    (SOURCE.len(), SOURCE.len(), "contract Appended {}\n".to_string()),
                ]),
            )]);
            apply_updates(&mut input.input.sources, updates.clone());
            state.record_source_updates(&updates);
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.project_mut().update_output_selection(|selection| {
        selection
            .0
            .entry("*".to_string())
            .or_default()
            .insert(String::new(), vec!["ast".to_string()]);
    });
    let path = project.add_test("Edited", SOURCE).unwrap();
    let compile = || {
        let output = ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(EditingPreprocessor)
            .compile()
            .unwrap();
        output.assert_success();
        output
    };
    let edits = |output: &ProjectCompileOutput<MultiCompiler>| {
        let (_, build) = output.builds().next().unwrap();
        let (id, _) = build.source_id_to_path.iter().find(|(_, p)| **p == path).unwrap();
        build.source_edits[id].clone()
    };

    let compiled = compile();
    let start = SOURCE.find("1;").unwrap();
    let expected = vec![
        SourceEdit { start, end: start + 1, len: 9 },
        SourceEdit { start: SOURCE.len(), end: SOURCE.len(), len: 21 },
    ];
    assert_eq!(edits(&compiled), expected);

    // Solc reports locations in the edited source.
    let ast = compiled.find_first("Second").unwrap().ast.as_ref().unwrap();
    let second = ast
        .nodes
        .iter()
        .find(|node| node.other.get("name").is_some_and(|name| name == "Second"))
        .unwrap();
    let compiled_start = second.src.start;
    assert_eq!(compiled_start, SOURCE.find("contract Second").unwrap() + 8);
    assert_eq!(
        SourceEdit::original_offset(&expected, compiled_start),
        SOURCE.find("contract Second").unwrap()
    );

    // Cached builds are read back from the build info.
    let cached = compile();
    assert!(cached.is_unchanged());
    assert_eq!(edits(&cached), expected);
}

#[test]
fn build_info_uses_filesystem_content_for_preprocessed_source_alias() {
    const DISK_SOURCE: &str = r#"// disk source
pragma solidity 0.8.26;
contract Dependency {
    function diskOnlyMarker() external pure returns (uint256) {
        return 1;
    }
}
"#;
    const PREPROCESSED_MARKER: &str =
        "// preprocessed source with a deliberately much longer leading comment";

    #[derive(Debug)]
    struct MutatingPreprocessor;

    impl Preprocessor<MultiCompiler> for MutatingPreprocessor {
        fn preprocess(
            &self,
            _compiler: &MultiCompiler,
            input: &mut MultiCompilerInput,
            _paths: &ProjectPathsConfig<MultiCompilerLanguage>,
            _mocks: &mut HashSet<PathBuf>,
        ) -> foundry_compilers::error::Result<()> {
            let MultiCompilerInput::Solc(input) = input else {
                return Ok(());
            };
            let source = input.input.sources.get_mut(Path::new("src/Dependency.sol")).unwrap();
            source.content = source.content.replace("// disk source", PREPROCESSED_MARKER).into();
            Ok(())
        }
    }

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.26");
    project.project_mut().build_info = true;
    project.project_mut().update_output_selection(|selection| {
        selection
            .0
            .entry("*".to_string())
            .or_default()
            .insert(String::new(), vec!["ast".to_string()]);
    });
    project.add_source("Dependency.sol", DISK_SOURCE).unwrap();
    project
        .add_source(
            "Consumer.sol",
            r#"pragma solidity 0.8.26;
import "src//Dependency.sol";
contract Consumer is Dependency {}
"#,
        )
        .unwrap();

    let compiled = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(MutatingPreprocessor)
        .compile()
        .unwrap();
    compiled.assert_success();

    let build_info_path =
        fs::read_dir(project.project().build_info_path()).unwrap().next().unwrap().unwrap().path();
    let build_info: serde_json::Value = utils::read_json_file(&build_info_path).unwrap();
    let exact_content =
        build_info["input"]["sources"]["src/Dependency.sol"]["content"].as_str().unwrap();
    let alias_content =
        build_info["input"]["sources"]["src//Dependency.sol"]["content"].as_str().unwrap();
    assert!(exact_content.starts_with(PREPROCESSED_MARKER));
    assert_eq!(alias_content, DISK_SOURCE);
    assert_ne!(exact_content, alias_content);

    let alias_source = &build_info["output"]["sources"]["src//Dependency.sol"];
    let alias_id = alias_source["id"].as_u64().unwrap() as usize;
    let parse_src = |src: &str| {
        let mut parts = src.split(':').map(|part| part.parse::<usize>().unwrap());
        (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap())
    };
    let (start, length, id) = parse_src(alias_source["ast"]["src"].as_str().unwrap());
    assert_eq!(start, alias_content.find("pragma").unwrap());
    assert_eq!((start + length, id), (alias_content.len(), alias_id));

    let contract = alias_source["ast"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["nodeType"] == "ContractDefinition" && node["name"] == "Dependency")
        .unwrap();
    let (start, length, id) = parse_src(contract["src"].as_str().unwrap());
    assert_eq!(id, alias_id);
    assert!(alias_content.get(start..start + length).unwrap().contains("contract Dependency"));
}

#[derive(Debug, Default)]
struct CountingArtifacts {
    checks: AtomicUsize,
    fail: bool,
}

impl ArtifactOutput for CountingArtifacts {
    type Artifact = CompactContractBytecode;
    type CompilerContract = Contract;

    fn contract_to_artifact(
        &self,
        _: &Path,
        _: &str,
        contract: Contract,
        _: Option<&SourceFile>,
    ) -> Self::Artifact {
        contract.into()
    }

    fn standalone_source_file_to_artifact(
        &self,
        _: &Path,
        _: &VersionedSourceFile,
    ) -> Option<Self::Artifact> {
        None
    }

    fn is_dirty(&self, _: &ArtifactFile<Self::Artifact>) -> Result<bool> {
        self.checks.fetch_add(1, Ordering::Relaxed);
        if self.fail {
            return Err(SolcError::msg("cannot check extra outputs"));
        }
        Ok(false)
    }
}

#[test]
fn checks_extra_outputs_once_per_cache_snapshot() {
    let mut project = TempProject::<MultiCompiler, CountingArtifacts>::with_artifacts(
        ProjectPathsConfig::builder(),
        CountingArtifacts::default(),
    )
    .unwrap();
    project.set_solc("0.8.30");
    project.add_basic_source("A", "^0.8.0").unwrap();
    project.add_basic_source("B", "^0.8.0").unwrap();
    project.compile().unwrap().assert_success();

    project.project_mut().no_compile = true;
    assert!(project.compile().unwrap().is_unchanged());
    assert_eq!(project.project().artifacts.checks.swap(0, Ordering::Relaxed), 2);

    // A handler error on the next snapshot still invalidates both sources.
    project.project_mut().artifacts.fail = true;
    assert!(matches!(project.compile(), Err(SolcError::StaleSources(files)) if files.len() == 2));
    assert_eq!(project.project().artifacts.checks.load(Ordering::Relaxed), 1);
}

// https://github.com/foundry-rs/foundry/issues/13057
// Tests that extra output files (.bin) are correctly generated for each profile
// when the same contract is compiled with multiple profiles using the SAME solc version.
// The bug was that find_artifact() only matched by version, not profile, so all profiles
// would write to the same .bin file path.
#[test]
fn extra_output_files_with_multiple_profiles() {
    // Configure artifacts handler with extra output files (bytecode)
    let handler = ConfigurableArtifacts {
        additional_files: ExtraOutputFiles { bytecode: true, ..Default::default() },
        ..Default::default()
    };

    let paths = ProjectPathsConfig::builder();
    let mut project =
        TempProject::<MultiCompiler, ConfigurableArtifacts>::with_artifacts(paths, handler)
            .unwrap();

    // Fix solc version to ensure both profiles use the SAME version
    // This is critical - the bug only manifests when version is the same but profile differs
    project.set_solc("0.8.26");

    // Default profile: optimizer disabled
    project.project_mut().settings.solc.optimizer.enabled = Some(false);

    // Add a contract that will be compiled with both profiles
    let counter_path = project
        .add_source(
            "Counter.sol",
            r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Counter {
    uint256 public count;
    function increment() public { count++; }
    function decrement() public { count--; }
}
"#,
        )
        .unwrap();

    // Add a contract that imports Counter and requires the optimized profile
    let optimized_path = project
        .add_source(
            "Optimized.sol",
            r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "./Counter.sol";

contract Optimized {
    Counter public counter;
    constructor() { counter = new Counter(); }
}
"#,
        )
        .unwrap();

    // Add a contract that imports Counter and uses default profile
    project
        .add_source(
            "Simple.sol",
            r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "./Counter.sol";

contract Simple {
    Counter public counter;
}
"#,
        )
        .unwrap();

    // Create optimized profile with high optimizer runs (same solc version, different settings)
    let mut optimized_settings = project.project().settings.clone();
    optimized_settings.solc.optimizer.enabled = Some(true);
    optimized_settings.solc.optimizer.runs = Some(10000);
    project.project_mut().additional_settings.insert("optimized".to_string(), optimized_settings);

    // Add restriction: Optimized.sol requires optimizer_runs >= 10000
    let optimized_restriction = RestrictionsWithVersion {
        restrictions: MultiCompilerRestrictions {
            solc: SolcRestrictions {
                optimizer_runs: Restriction { min: Some(10000), ..Default::default() },
                ..Default::default()
            },
            ..Default::default()
        },
        version: None,
        compiler: None,
    };
    project.project_mut().restrictions.insert(optimized_path, optimized_restriction);

    // Compile
    let output = project.compile().unwrap();
    output.assert_success();

    // Counter.sol should be compiled with BOTH profiles since it's imported by both
    // Simple.sol (default) and Optimized.sol (optimized)
    let counter_artifacts: Vec<_> =
        output.artifact_ids().filter(|(id, _)| id.source == counter_path).collect();

    // Verify same version, different profiles
    let versions: HashSet<_> = counter_artifacts.iter().map(|(id, _)| &id.version).collect();
    let profiles: HashSet<_> =
        counter_artifacts.iter().map(|(id, _)| id.profile.as_str()).collect();

    assert_eq!(versions.len(), 1, "expected same solc version for both profiles");
    assert!(
        profiles.contains("default") && profiles.contains("optimized"),
        "expected Counter with both profiles, got: {profiles:?}",
    );

    // Check that .bin files were generated for each profile
    let artifacts_dir = project.paths().artifacts.clone();
    let counter_dir = artifacts_dir.join("Counter.sol");

    let bin_files: Vec<_> = fs::read_dir(&counter_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".bin"))
        .collect();

    // We should have exactly 2 .bin files (one per profile)
    // Without the fix, only 1 .bin would exist because find_artifact() returns the same
    // artifact for both profiles (matches by version only), causing the second write to
    // overwrite the first.
    assert_eq!(bin_files.len(), 2, "expected 2 .bin files (one per profile), got: {bin_files:?}");

    // Overwriting only the optimized artifact must not invalidate the default profile.
    let path = |profile: &str| {
        &counter_artifacts.iter().find(|(id, _)| id.profile == profile).unwrap().0.path
    };
    fs::copy(path("default"), path("optimized")).unwrap();
    project.project_mut().no_compile = true;
    assert!(project.project().compile_file(&counter_path).unwrap().is_unchanged());
    assert!(
        matches!(project.compile(), Err(SolcError::StaleSources(files)) if files == [counter_path])
    );
}

// https://github.com/foundry-rs/compilers/issues/112
#[test]
fn standard_json_input_uses_correct_nested_library_sources() {
    // This test verifies that standard_json_input uses the same sources as forge build
    // when there are nested library dependencies with their own vendored dependencies.
    //
    // Scenario:
    // - Root project has lib/PBT which has its own lib/openzeppelin-contracts
    // - PBTSimple.sol imports from its vendored openzeppelin (relative import)
    // - Test.sol imports PBTSimple
    //
    // The standard_json_input should use lib/PBT/lib/openzeppelin-contracts for PBT's imports,
    // NOT lib/openzeppelin-contracts (if it existed at root).

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    // Create PBT library with its own vendored openzeppelin
    let pbt_src = project.root().join("lib/PBT/src");
    let pbt_oz = project.root().join("lib/PBT/lib/openzeppelin-contracts/contracts/access");
    fs::create_dir_all(&pbt_src).unwrap();
    fs::create_dir_all(&pbt_oz).unwrap();

    // PBT's vendored openzeppelin
    fs::write(
        pbt_oz.join("Ownable.sol"),
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
contract Ownable {
    address private _owner;
    constructor() { _owner = msg.sender; }
    function owner() public view returns (address) { return _owner; }
}"#,
    )
    .unwrap();

    // PBTSimple.sol uses relative import to its vendored openzeppelin
    fs::write(
        pbt_src.join("PBTSimple.sol"),
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import "../lib/openzeppelin-contracts/contracts/access/Ownable.sol";
contract PBTSimple is Ownable {
    uint256 public value;
    function setValue(uint256 _value) public { value = _value; }
}"#,
    )
    .unwrap();

    // Main contract imports PBTSimple
    project
        .add_source(
            "Test",
            r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import "@chiru-labs/pbt/PBTSimple.sol";
contract Test is PBTSimple {
    uint256 public number;
    function setNumber(uint256 newNumber) public { number = newNumber; }
}"#,
        )
        .unwrap();

    // Add remapping for PBT
    project.project_mut().paths.remappings.push(Remapping {
        context: None,
        name: "@chiru-labs/pbt/".into(),
        path: "lib/PBT/src/".into(),
    });

    // Compile should succeed
    let compiled = project.compile().unwrap();
    compiled.assert_success();

    // Now check standard_json_input
    let std_json =
        project.project().standard_json_input(&project.sources_path().join("Test.sol")).unwrap();

    let source_paths: Vec<_> = std_json.sources.iter().map(|(p, _)| p.clone()).collect();

    // The key assertion: PBTSimple.sol should import from its vendored openzeppelin,
    // at lib/PBT/lib/openzeppelin-contracts
    let has_pbt_vendored_oz = source_paths
        .iter()
        .any(|p| p.to_string_lossy().contains("lib/PBT/lib/openzeppelin-contracts"));

    assert!(
        has_pbt_vendored_oz,
        "standard_json_input should include PBT's vendored openzeppelin (lib/PBT/lib/openzeppelin-contracts), got: {source_paths:?}"
    );

    // Ensure it's NOT using root openzeppelin (which doesn't even exist in this test)
    let has_wrong_oz = source_paths.iter().any(|p| {
        let s = p.to_string_lossy();
        s.contains("lib/openzeppelin-contracts")
            && !s.contains("lib/PBT/lib/openzeppelin-contracts")
    });
    assert!(
        !has_wrong_oz,
        "standard_json_input should NOT include root openzeppelin, got: {source_paths:?}"
    );
}

// https://github.com/foundry-rs/compilers/issues/112
// Additional test: when both root and nested openzeppelin exist
#[test]
fn standard_json_input_handles_conflicting_nested_dependencies() {
    // This test verifies the core issue #112 scenario:
    // - Root project has lib/openzeppelin-contracts
    // - Root project also has lib/PBT which has its own lib/openzeppelin-contracts
    // - PBTSimple.sol uses relative import: ../lib/openzeppelin-contracts/...
    // - Root project uses remapping: @openzeppelin/=lib/openzeppelin-contracts/
    //
    // The key issue: standard_json_input was incorrectly using lib/openzeppelin-contracts
    // for PBT's relative imports instead of lib/PBT/lib/openzeppelin-contracts.

    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();

    // Create root project's openzeppelin with a utility contract
    let root_oz = project.root().join("lib/openzeppelin-contracts/contracts/utils");
    fs::create_dir_all(&root_oz).unwrap();
    fs::write(
        root_oz.join("Strings.sol"),
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
library Strings {
    function toString(uint256 value) internal pure returns (string memory) {
        return "root-v4.7.0";
    }
}"#,
    )
    .unwrap();

    // Create PBT library with its own vendored openzeppelin with Ownable
    let pbt_src = project.root().join("lib/PBT/src");
    let pbt_oz_access = project.root().join("lib/PBT/lib/openzeppelin-contracts/contracts/access");
    fs::create_dir_all(&pbt_src).unwrap();
    fs::create_dir_all(&pbt_oz_access).unwrap();

    fs::write(
        pbt_oz_access.join("Ownable.sol"),
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
contract Ownable {
    address private _owner;
    constructor() { _owner = msg.sender; }
    function owner() public view returns (address) { return _owner; }
}"#,
    )
    .unwrap();

    // PBTSimple.sol uses relative import to its vendored openzeppelin
    fs::write(
        pbt_src.join("PBTSimple.sol"),
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import "../lib/openzeppelin-contracts/contracts/access/Ownable.sol";
contract PBTSimple is Ownable {
    uint256 public value;
}"#,
    )
    .unwrap();

    // Main contract imports PBTSimple and uses root openzeppelin's Strings
    project
        .add_source(
            "Test",
            r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import "@chiru-labs/pbt/PBTSimple.sol";
import "@openzeppelin/contracts/utils/Strings.sol";
contract Test is PBTSimple {
    function getNumber() public pure returns (string memory) {
        return Strings.toString(42);
    }
}"#,
        )
        .unwrap();

    // Add remappings
    project.project_mut().paths.remappings.push(Remapping {
        context: None,
        name: "@chiru-labs/pbt/".into(),
        path: "lib/PBT/src/".into(),
    });
    project.project_mut().paths.remappings.push(Remapping {
        context: None,
        name: "@openzeppelin/".into(),
        path: "lib/openzeppelin-contracts/".into(),
    });

    // Compile should succeed
    let compiled = project.compile().unwrap();
    compiled.assert_success();

    // Now check standard_json_input
    let std_json =
        project.project().standard_json_input(&project.sources_path().join("Test.sol")).unwrap();

    let source_paths: Vec<_> = std_json.sources.iter().map(|(p, _)| p.clone()).collect();

    // Should have PBT's vendored openzeppelin Ownable
    let has_pbt_vendored_ownable = source_paths.iter().any(|p| {
        p.to_string_lossy()
            .contains("lib/PBT/lib/openzeppelin-contracts/contracts/access/Ownable.sol")
    });

    // Should have root openzeppelin Strings
    let has_root_strings = source_paths.iter().any(|p| {
        let s = p.to_string_lossy();
        s.contains("lib/openzeppelin-contracts/contracts/utils/Strings.sol")
            && !s.contains("lib/PBT/lib/openzeppelin-contracts")
    });

    assert!(
        has_pbt_vendored_ownable,
        "standard_json_input should include PBT's vendored Ownable, got: {source_paths:?}"
    );
    assert!(
        has_root_strings,
        "standard_json_input should include root openzeppelin's Strings, got: {source_paths:?}"
    );

    // Verify the standard_json_input can actually compile with solc
    if let Ok(solc) = Solc::find_or_install(&Version::new(0, 8, 28)) {
        let compiler_errors: Vec<_> = solc
            .compile(&std_json)
            .unwrap()
            .errors
            .into_iter()
            .filter_map(|e| e.severity.is_error().then_some(e.message))
            .collect();
        assert!(
            compiler_errors.is_empty(),
            "standard_json_input should compile without errors: {compiler_errors:?}"
        );
    }
}

#[test]
fn can_flatten_aliased_errors_and_events() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    for source in ["First", "Second"] {
        project
            .add_source(source, "pragma solidity ^0.8.22; error Failure(); event Success();")
            .unwrap();
    }
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity ^0.8.22;
import {Failure as FirstFailure, Success as FirstSuccess} from "./First.sol";
import {Failure as SecondFailure, Success as SecondSuccess} from "./Second.sol";
contract Target {
    function run(bool first) external {
        if (first) {
            emit FirstSuccess();
            revert FirstFailure();
        }
        emit SecondSuccess();
        revert SecondFailure();
    }
}
"#,
        )
        .unwrap();
    let original = project.project().compile_file(&target).unwrap();
    original.assert_success();
    let original_abi = original.find_first("Target").unwrap().abi.clone();
    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let flattened = project.add_source("Flattened", result).unwrap();
    let compiled = project.project().compile_file(flattened).unwrap();
    compiled.assert_success();
    assert_eq!(original_abi, compiled.find_first("Target").unwrap().abi);
}

#[test]
fn can_flatten_with_existing_renamed_identifier() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project
        .add_source("First", "pragma solidity ^0.8.15; contract Token {} contract Token_0 {}")
        .unwrap();
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity ^0.8.15;
import {Token as FirstToken, Token_0} from "./First.sol";
contract Token {}
contract Target is FirstToken, Token, Token_0 {}
"#,
        )
        .unwrap();
    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[test]
#[ignore = "set FLATTEN_CORPUS to a JSON manifest of roots, remappings, settings, solc, and targets"]
fn can_flatten_contract_corpus() {
    let manifest = PathBuf::from(env::var("FLATTEN_CORPUS").unwrap());
    let entries: Vec<serde_json::Value> =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let mut results = Vec::new();
    for entry in entries {
        let root = PathBuf::from(entry["root"].as_str().unwrap());
        let paths = ProjectPathsConfig::builder()
            .root(&root)
            .libs([root.join("lib"), root.join("node_modules")])
            .remappings(
                entry["remappings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r.as_str().unwrap().parse::<Remapping>().unwrap()),
            )
            .build()
            .unwrap();
        let mut compiler = MultiCompiler::default();
        if let Some(version) = entry["solc"].as_str() {
            compiler.solc = Some(SolcCompiler::Specific(
                Solc::find_or_install(&version.parse().unwrap()).unwrap(),
            ));
        }
        let mut project =
            Project::builder().paths(paths).ephemeral().no_artifacts().build(compiler).unwrap();
        project.settings.solc.settings = serde_json::from_value(entry["settings"].clone()).unwrap();
        project.settings.solc.output_selection = OutputSelection::ast_output_selection();
        let output = tempfile::tempdir_in(&root).unwrap();
        let mut targets = entry["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|target| root.join(target.as_str().unwrap()))
            .collect::<Vec<_>>();
        assert!(!targets.is_empty());
        if entry["aggregate"].as_bool().unwrap_or_default() {
            let imports = targets
                .iter()
                .enumerate()
                .map(|(i, path)| {
                    format!(
                        "import * as Source{i} from \"{}\";\n",
                        path.strip_prefix(&root).unwrap().display()
                    )
                })
                .collect::<String>();
            let aggregate = output.path().join("Aggregate.sol");
            fs::write(
                &aggregate,
                format!("pragma solidity {};\n{imports}", entry["solc"].as_str().unwrap()),
            )
            .unwrap();
            targets = vec![aggregate];
        }
        for target in targets {
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let flattener = match Flattener::new(project.clone(), &target) {
                    Ok(flattener) => flattener,
                    Err(err) => {
                        let status = match project.compile_file(&target) {
                            Ok(output) if !output.has_compiler_errors() => "setup",
                            _ => "input",
                        };
                        return (status, err.to_string());
                    }
                };
                let flattened = flattener.flatten();
                let path = output.path().join("Flattened.sol");
                fs::write(&path, &flattened).unwrap();
                match project.compile_file(&path) {
                    Ok(compiled) if !compiled.has_compiler_errors() => ("ok", String::new()),
                    result => {
                        fs::write(
                            manifest.parent().unwrap().join(format!(
                                "{}-failure-{}.sol",
                                root.file_name().unwrap().to_string_lossy(),
                                results.len()
                            )),
                            flattened,
                        )
                        .unwrap();
                        (
                            "output",
                            match result {
                                Ok(compiled) => compiled.to_string(),
                                Err(err) => err.to_string(),
                            },
                        )
                    }
                }
            }));
            let (status, error) = attempt.unwrap_or_else(|err| {
                (
                    "panic",
                    err.downcast_ref::<String>()
                        .cloned()
                        .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default(),
                )
            });
            eprintln!("{status}: {}", target.display());
            results.push(serde_json::json!({"target":target,"status":status,"error":error}));
        }
    }
    fs::write(
        manifest.with_extension("results.json"),
        serde_json::to_vec_pretty(&results).unwrap(),
    )
    .unwrap();
    assert!(
        results.iter().all(|result| result["status"] == "ok"),
        "see {}",
        manifest.with_extension("results.json").display()
    );
}

#[test]
fn can_flatten_legacy_type_references() {
    for version in ["0.5.17", "0.6.12", "0.7.6"] {
        let project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.add_source("First", format!("pragma solidity {version}; contract Kind {{ struct Item {{ uint value; }} enum State {{ A }} }}")).unwrap();
        let target = project
            .add_source(
                "Target",
                format!(
                    r#"pragma solidity {version};
import {{Kind as Alias}} from "./First.sol";
contract Kind {{}}
contract Target is Alias {{
    function run(Alias first) public pure returns (Alias) {{
        Alias.Item memory item = Alias.Item(1);
        Alias.State state = Alias.State.A;
        return first;
    }}
}}
"#
                ),
            )
            .unwrap();
        let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
        let flattened = project.add_source("Flattened", result).unwrap();
        project.project().compile_file(flattened).unwrap().assert_success();
    }
}

#[test]
fn can_flatten_overloaded_events_without_changing_abi() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity ^0.8.22;
/// @param value The number.
event Notice(uint256 indexed value);
/// @param value The address.
event Notice(address value) anonymous;
contract Notice_0 {}
contract Target {
    function run() external {
        emit Notice(uint256(1));
        emit Notice(address(1));
    }
}
"#,
        )
        .unwrap();
    let original = project.project().compile_file(&target).unwrap();
    original.assert_success();
    let original_abi = original.find_first("Target").unwrap().abi.clone();
    let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let path = project.add_source("Flattened", flattened).unwrap();
    let compiled = project.project().compile_file(path).unwrap();
    compiled.assert_success();
    assert_eq!(original_abi, compiled.find_first("Target").unwrap().abi);
}

#[test]
fn can_flatten_legacy_error_signatures() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    for name in ["First", "Second"] {
        project
            .add_source(
                name,
                r#"pragma solidity 0.8.4;
struct Value { uint256 number; }
/// @param value The failing value.
error Failure(Value value);
"#,
            )
            .unwrap();
    }
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity 0.8.4;
import {Failure as FirstFailure, Value as FirstValue} from "./First.sol";
import {Failure as SecondFailure, Value as SecondValue} from "./Second.sol";
contract Target {
    function run(bool first) external pure {
        if (first) revert FirstFailure(FirstValue(1));
        revert SecondFailure(SecondValue(2));
    }
}
"#,
        )
        .unwrap();
    let original = project.project().compile_file(&target).unwrap();
    original.assert_success();
    let original_abi = original.find_first("Target").unwrap().abi.clone();
    let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let path = project.add_source("Flattened", flattened).unwrap();
    let compiled = project.project().compile_file(path).unwrap();
    compiled.assert_success();
    let abi = compiled.find_first("Target").unwrap().abi.as_ref().unwrap();
    assert_eq!(
        original_abi
            .unwrap()
            .errors
            .values()
            .flatten()
            .map(|error| error.signature())
            .collect::<Vec<_>>(),
        abi.errors.values().flatten().map(|error| error.signature()).collect::<Vec<_>>()
    );
}

#[test]
fn can_flatten_singleton_errors_and_events_with_member_names() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project
        .add_source(
            "Declarations",
            "pragma solidity ^0.8.22; error Failure(uint256 value); event Notice(uint256 value);",
        )
        .unwrap();
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity ^0.8.22;
import {Failure as ImportedFailure, Notice as ImportedNotice} from "./Declarations.sol";
contract Base {
    error Failure(uint128 value);
    event Notice(uint128 value);
}
contract Target is Base {
    function run() external {
        emit ImportedNotice(1);
        revert ImportedFailure(1);
    }
}
"#,
        )
        .unwrap();
    let original = project.project().compile_file(&target).unwrap();
    original.assert_success();
    let original_abi = original.find_first("Target").unwrap().abi.clone();
    let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let path = project.add_source("Flattened", flattened).unwrap();
    let compiled = project.project().compile_file(path).unwrap();
    compiled.assert_success();
    assert_eq!(original_abi, compiled.find_first("Target").unwrap().abi);
}

#[test]
fn can_flatten_errors_and_events_with_shadowed_namespace_names() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    for name in ["First", "Second"] {
        project
            .add_source(name, "pragma solidity ^0.8.22; error Failure(); event Notice();")
            .unwrap();
    }
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity ^0.8.22;
import {Failure as FirstFailure, Notice as FirstNotice} from "./First.sol";
import {Failure as SecondFailure, Notice as SecondNotice} from "./Second.sol";
contract Base {
    uint256 internal Notice_0;
    uint256 internal Failure_0;
}
contract Target is Base {
    function run(bool first, uint256 Notice_1, uint256 Failure_1) external {
        uint256 Notice_2 = Notice_1;
        uint256 Failure_2 = Failure_1;
        if (first) {
            emit FirstNotice();
            revert FirstFailure();
        }
        emit SecondNotice();
        revert SecondFailure();
    }
}
"#,
        )
        .unwrap();
    let original = project.project().compile_file(&target).unwrap();
    original.assert_success();
    let original_abi = original.find_first("Target").unwrap().abi.clone();
    let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let path = project.add_source("Flattened", flattened).unwrap();
    let compiled = project.project().compile_file(path).unwrap();
    compiled.assert_success();
    assert_eq!(original_abi, compiled.find_first("Target").unwrap().abi);
}

#[test]
fn can_flatten_singleton_value_alias_shadowing() {
    for (declaration, member, expression) in [
        ("uint256 constant value = 7;", "uint256 constant value = 9;", "original"),
        (
            "function value() pure returns (uint256) { return 7; }",
            "function value() internal pure returns (uint256) { return 9; }",
            "original()",
        ),
        (
            "function value() pure returns (uint256) { return 7; }",
            "modifier value() { _; }",
            "original()",
        ),
    ] {
        let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.project_mut().settings.solc.metadata = Some(BytecodeHash::None.into());
        project
            .add_source("Declaration", format!("pragma solidity ^0.8.22; {declaration}"))
            .unwrap();
        let target = project
            .add_source(
                "Target",
                format!(
                    r#"pragma solidity ^0.8.22;
import {{value as original}} from "./Declaration.sol";
contract Target {{
    {member}
    function run() external pure returns (uint256) {{ return {expression}; }}
}}
"#
                ),
            )
            .unwrap();
        let original = project.project().compile_file(&target).unwrap();
        original.assert_success();
        let original_code =
            original.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap();
        let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
        let path = project.add_source("Flattened", flattened).unwrap();
        let compiled = project.project().compile_file(path).unwrap();
        compiled.assert_success();
        assert_eq!(
            original_code,
            compiled.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap(),
            "{declaration}"
        );
    }
}

#[test]
fn can_flatten_singleton_type_alias_shadowing() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project
        .add_source("Declaration", "pragma solidity ^0.8.22; struct Value { uint256 original; }")
        .unwrap();
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity ^0.8.22;
import {Value as OriginalValue} from "./Declaration.sol";
contract Target {
    struct Value { uint256 different; }
    function run() external pure returns (uint256) {
        OriginalValue memory data = OriginalValue({original: 7});
        return data.original;
    }
}
"#,
        )
        .unwrap();
    let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let path = project.add_source("Flattened", flattened).unwrap();
    project.project().compile_file(path).unwrap().assert_success();
}

#[test]
fn can_flatten_qualified_import_with_trivia() {
    for reference in [
        "Namespace.Inner.Failure",
        "Namespace /* . */ . Inner // .\n . Failure",
        "Namespace /* λ. */ . /* Inner. */ Inner . /* Failure. */ Failure",
        "Namespace\n . Inner\r\n . Failure",
    ] {
        let project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.add_source("Declaration", "pragma solidity ^0.8.22; error Failure();").unwrap();
        project
            .add_source(
                "Reexport",
                r#"pragma solidity ^0.8.22; import * as Inner from "./Declaration.sol";"#,
            )
            .unwrap();
        let target = project
            .add_source(
                "Target",
                format!(
                    r#"pragma solidity ^0.8.22;
import * as Namespace from "./Reexport.sol";
contract Target {{
    function run() external pure {{
        revert {reference}();
    }}
}}
"#
                ),
            )
            .unwrap();
        let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
        let path = project.add_source("Flattened", flattened).unwrap();
        project.project().compile_file(path).unwrap().assert_success();
    }
}

#[test]
fn can_flatten_singleton_alias_in_local_scope() {
    for (parameters, statement) in [("uint256 value", ""), ("", "uint256 value = 9;")] {
        let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.project_mut().settings.solc.metadata = Some(BytecodeHash::None.into());
        project
            .add_source("Declaration", "pragma solidity ^0.8.22; uint256 constant value = 7;")
            .unwrap();
        let target = project
            .add_source(
                "Target",
                format!(
                    r#"pragma solidity ^0.8.22;
import {{value as original}} from "./Declaration.sol";
contract Target {{
    function run({parameters}) external pure returns (uint256) {{
        {statement}
        return original;
    }}
}}
"#
                ),
            )
            .unwrap();
        let original = project.project().compile_file(&target).unwrap();
        original.assert_success();
        let original_code =
            original.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap();
        let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
        let path = project.add_source("Flattened", flattened).unwrap();
        let compiled = project.project().compile_file(path).unwrap();
        compiled.assert_success();
        assert_eq!(
            original_code,
            compiled.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap()
        );
    }
}

#[test]
fn can_flatten_preserve_contract_type_name() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.project_mut().settings.solc.optimizer.enabled = Some(true);
    project.project_mut().settings.solc.metadata = Some(BytecodeHash::None.into());
    project.add_source("First", "pragma solidity ^0.8.22; contract Token {}").unwrap();
    project.add_source("Second", "pragma solidity ^0.8.22; contract Token {}").unwrap();
    let target = project
        .add_source(
            "Target",
            r#"pragma solidity ^0.8.22;
import {Token as FirstToken} from "./First.sol";
import * as Second from "./Second.sol";
contract Target {
    function first() external pure returns (string memory) { return type(FirstToken).name; }
    function second() external pure returns (string memory) { return type(Second.Token).name; }
    function choose(string memory) internal pure returns (uint256) { return 1; }
    function choose(bytes32) internal pure returns (uint256) { return 2; }
    function overloaded() external pure returns (uint256) { return choose(type(Second.Token).name); }
}
"#,
        )
        .unwrap();
    let original = project.project().compile_file(&target).unwrap();
    original.assert_success();
    let original_code =
        original.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap();
    let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    let path = project.add_source("Flattened", flattened).unwrap();
    let compiled = project.project().compile_file(path).unwrap();
    compiled.assert_success();
    assert_eq!(
        original_code,
        compiled.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap()
    );
}

#[test]
fn can_flatten_singleton_alias_in_assembly_scope() {
    for assembly in [
        "let value := 9 result := add(original, value)",
        "{ let value := 9 result := add(original, value) }",
        "if original { let value := 9 result := add(original, value) }",
        "switch original case 7 { let value := 9 result := add(original, value) } default { result := original }",
        "for { let value := 0 } lt(value, 1) { value := add(value, 1) } { result := add(original, value) }",
        "for { let i := 0 } lt(i, 1) { let value := original i := add(i, value) } { let value := 9 result := add(original, value) }",
        "function value() -> r { r := original } result := value()",
        "function f(value) -> r { r := add(original, value) } result := f(9)",
        "function f() -> value { value := original } result := f()",
        "let value := 9 let value_0 := 11 result := add(original, add(value, value_0))",
        "let value let value_0 let value_1 result := original",
        "function value() {} result := original",
        "function f(value) -> out { out := original } result := f(9)",
        "function f() -> value { value := original leave } result := f()",
        "function f() -> value, value_0 { value := original value_0 := 9 } let a, b := f() result := add(a, b)",
        "let value := 9 switch original case 7 { result := original } default { let value_0 result := add(original, value) }",
        "for { let value := 0 } lt(value, 3) { value := add(value, 1) } { if eq(value, 0) { continue } result := original break }",
    ] {
        let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.project_mut().settings.solc.metadata = Some(BytecodeHash::None.into());
        project
            .add_source("Declaration", "pragma solidity ^0.8.22; uint256 constant value = 7;")
            .unwrap();
        let target = project
            .add_source(
                "Target",
                format!(
                    r#"pragma solidity ^0.8.22;
import {{value as original}} from "./Declaration.sol";
contract Target {{
    function run() external pure returns (uint256 result) {{
        assembly {{
            {assembly}
        }}
    }}
}}
"#
                ),
            )
            .unwrap();
        let original = project.project().compile_file(&target).unwrap();
        original.assert_success();
        let original_code =
            original.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap();
        let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
        let path = project.add_source("Flattened", flattened).unwrap();
        let compiled = project.project().compile_file(path).unwrap();
        compiled.assert_success();
        assert_eq!(
            original_code,
            compiled.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap()
        );
    }
}

#[test]
fn can_flatten_builtin_aliases() {
    for (name, body) in [
        ("add", "assembly { result := original }"),
        ("mload", "assembly { result := original }"),
        ("gas", "assembly { result := original }"),
        ("block", "result = original + block.number;"),
        ("msg", "result = original + msg.value;"),
        ("block", "result = block.number;"),
        ("msg", "result = msg.value;"),
    ] {
        let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
        project.project_mut().settings.solc.metadata = Some(BytecodeHash::None.into());
        project
            .add_source(
                "Declaration",
                format!("pragma solidity ^0.8.22; uint256 constant {name} = 7;"),
            )
            .unwrap();
        let target = project
            .add_source(
                "Target",
                format!(
                    r#"pragma solidity ^0.8.22;
import {{{name} as original}} from "./Declaration.sol";
contract Target {{
    function run() external payable returns (uint256 result) {{ {body} }}
}}
"#
                ),
            )
            .unwrap();
        let original = project.project().compile_file(&target).unwrap();
        original.assert_success();
        let original_code =
            original.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap();
        let flattened = Flattener::new(project.project().clone(), &target).unwrap().flatten();
        let path = project.add_source("Flattened", flattened).unwrap();
        let compiled = project.project().compile_file(path).unwrap();
        compiled.assert_success();
        assert_eq!(
            original_code,
            compiled.find_first("Target").unwrap().get_deployed_bytecode_bytes().unwrap(),
            "{name}"
        );
    }
}

#[test]
fn can_flatten_spdx_string_literal() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A",
            r#"pragma solidity ^0.8.10;
contract A {
    event Message(string value);
    function a() external { emit Message("SPDX-License-Identifier: MIT"); }
}
"#,
        )
        .unwrap();

    let target = project
        .add_source(
            "B",
            r#"pragma solidity ^0.8.10;
import "./A.sol";
contract B is A {
    function b() external { emit Message("SPDX-License-Identifier: MIT"); }
}
"#,
        )
        .unwrap();

    test_flatteners(&project, &target, |result| {
        assert_eq!(
            result,
            r#"pragma solidity ^0.8.10;

// src/A.sol

contract A {
    event Message(string value);
    function a() external { emit Message("SPDX-License-Identifier: MIT"); }
}

// src/B.sol

contract B is A {
    function b() external { emit Message("SPDX-License-Identifier: MIT"); }
}
"#
        );
    });
}

#[test]
fn can_flatten_spdx_comment_on_code_line() {
    let project = TempProject::<MultiCompiler>::dapptools().unwrap();

    project
        .add_source(
            "A",
            r"pragma solidity ^0.8.10;
contract A {} // SPDX-License-Identifier: MIT
",
        )
        .unwrap();

    // Comments inside top-level nodes are not file-level license identifiers.
    project
        .add_source(
            "C",
            r"pragma /* SPDX-License-Identifier: MIT */ solidity ^0.8.10;
contract/* SPDX-License-Identifier: MIT */C {}
",
        )
        .unwrap();

    let target = project
        .add_source(
            "B",
            r#"/* SPDX-License-Identifier: MIT */ pragma solidity ^0.8.10; import "./A.sol"; import "./C.sol"; contract B is A, C {}
"#,
        )
        .unwrap();

    let result = Flattener::new(project.project().clone(), &target).unwrap().flatten();
    assert_eq!(
        result,
        "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.10;\n\n// src/A.sol\n\ncontract A {} \n\n// src/C.sol\n\ncontract/* SPDX-License-Identifier: MIT */C {}\n\n// src/B.sol\n    contract B is A, C {}\n"
    );
    let flattened = project.add_source("Flattened", result).unwrap();
    project.project().compile_file(flattened).unwrap().assert_success();
}

#[derive(Debug)]
struct ContextSensitivePreprocessor;

impl Preprocessor<MultiCompiler> for ContextSensitivePreprocessor {
    fn preprocess(
        &self,
        _compiler: &MultiCompiler,
        _input: &mut MultiCompilerInput,
        _paths: &ProjectPathsConfig<MultiCompilerLanguage>,
        _mocks: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        Ok(())
    }

    fn preprocess_with_dependencies(
        &self,
        _compiler: &MultiCompiler,
        input: &mut MultiCompilerInput,
        _paths: &ProjectPathsConfig<MultiCompilerLanguage>,
        _mocks: &mut HashSet<PathBuf>,
        _state: &mut PreprocessorState,
        source_units: &[PathBuf],
    ) -> Result<()> {
        if let MultiCompilerInput::Solc(input) = input
            && source_units.iter().any(|path| path == Path::new("src/Added.sol"))
            && let Some(source) = input.input.sources.get_mut(Path::new("test/Sensitive.t.sol"))
        {
            source.content = source.content.replace("return 1;", "return 2;").into();
        }
        Ok(())
    }

    fn is_source_context_sensitive(
        &self,
        source: &Path,
        paths: &ProjectPathsConfig<MultiCompilerLanguage>,
    ) -> bool {
        paths.is_test_or_script(source)
    }

    fn is_source_context_change_relevant(
        &self,
        previous: &BTreeSet<PathBuf>,
        current: &BTreeSet<PathBuf>,
    ) -> bool {
        previous.symmetric_difference(current).any(|path| path == Path::new("src/Added.sol"))
    }
}

#[test]
fn preprocessor_context_growth_preserves_insensitive_sources() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    for i in 0..5 {
        project
            .add_source(&format!("C{i}"), format!("pragma solidity ^0.8.0; contract C{i} {{}}"))
            .unwrap();
    }
    let compile = || {
        ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(ContextSensitivePreprocessor)
            .compile()
            .unwrap()
    };
    let output = compile();
    output.assert_success();
    assert_eq!(output.compiled_artifacts().artifact_files().count(), 5);

    project.add_test("Sensitive.t.sol", "pragma solidity ^0.8.0; contract Sensitive { function value() public pure returns (uint) { return 1; } }").unwrap();
    let output = compile();
    output.assert_success();
    assert_eq!(output.compiled_artifacts().artifact_files().count(), 1);
    assert!(output.compiled_artifacts().find_first("Sensitive").is_some());
    assert!(compile().is_unchanged());

    // Source-unit changes that cannot alter preprocessing keep context-sensitive artifacts.
    let irrelevant =
        project.add_source("Irrelevant", "pragma solidity ^0.8.0; contract Irrelevant {}").unwrap();
    let output = compile();
    output.assert_success();
    assert_eq!(output.compiled_artifacts().artifact_files().count(), 1);
    assert!(output.compiled_artifacts().find_first("Irrelevant").is_some());
    fs::remove_file(irrelevant).unwrap();
    assert!(compile().is_unchanged());
}

#[test]
fn preprocessor_context_growth_invalidates_out_of_scope_consumers() {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    project.set_solc("0.8.30");
    project.add_source("Unrelated", "pragma solidity ^0.8.0; contract Unrelated {}").unwrap();
    project.add_test("Sensitive.t.sol", "pragma solidity ^0.8.0; contract Sensitive { function value() public pure returns (uint) { return 1; } }").unwrap();
    project.add_source("Consumer", "pragma solidity ^0.8.0; import '../test/Sensitive.t.sol'; contract Consumer is Sensitive {}").unwrap();
    let compile = || {
        ProjectCompiler::new(project.project())
            .unwrap()
            .with_preprocessor(ContextSensitivePreprocessor)
            .compile()
            .unwrap()
    };
    let before = compile();
    before.assert_success();
    let added = project.add_source("Added", "pragma solidity ^0.8.0; contract Added {}").unwrap();
    let output =
        ProjectCompiler::with_sources(project.project(), Source::read_all([added]).unwrap())
            .unwrap()
            .with_preprocessor(ContextSensitivePreprocessor)
            .compile()
            .unwrap();
    output.assert_success();
    assert_eq!(output.compiled_artifacts().artifact_files().count(), 1);
    let cache = CompilerCache::<MultiCompilerSettings>::read(project.cache_path()).unwrap();
    assert_eq!(
        cache.files.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([PathBuf::from("src/Added.sol"), PathBuf::from("src/Unrelated.sol")])
    );

    let after = compile();
    after.assert_success();
    assert_eq!(after.compiled_artifacts().artifact_files().count(), 2);
    assert_ne!(
        before.find_first("Consumer").unwrap().get_deployed_bytecode_bytes().unwrap(),
        after.find_first("Consumer").unwrap().get_deployed_bytecode_bytes().unwrap()
    );
    assert!(compile().is_unchanged());

    // Keep the reference build from overwriting the incremental build's artifacts.
    let mut reference = project.project().clone();
    reference.cached = false;
    reference.no_artifacts = true;
    let clean = ProjectCompiler::new(&reference)
        .unwrap()
        .with_preprocessor(ContextSensitivePreprocessor)
        .compile()
        .unwrap();
    clean.assert_success();
    assert_eq!(
        after.find_first("Consumer").unwrap().get_deployed_bytecode_bytes().unwrap(),
        clean.find_first("Consumer").unwrap().get_deployed_bytecode_bytes().unwrap()
    );

    fs::remove_file(project.paths().sources.join("Added.sol")).unwrap();
    let removed = ProjectCompiler::new(project.project())
        .unwrap()
        .with_preprocessor(ContextSensitivePreprocessor)
        .compile()
        .unwrap();
    removed.assert_success();
    assert_eq!(removed.compiled_artifacts().artifact_files().count(), 2);
    assert_eq!(
        before.find_first("Consumer").unwrap().get_deployed_bytecode_bytes().unwrap(),
        removed.find_first("Consumer").unwrap().get_deployed_bytecode_bytes().unwrap()
    );
}

#[test]
fn can_compile_split_output_selection() {
    assert_split_output_selection("^0.8.10");
}

// Solc 0.4 reports empty contracts for the files that a part does not select.
#[test]
fn can_compile_split_output_selection_old_solc() {
    assert_split_output_selection("=0.4.26");
}

fn assert_split_output_selection(pragma: &str) {
    let mut project = TempProject::<MultiCompiler>::dapptools().unwrap();
    // The default settings select the AST, which keeps the input whole.
    project.project_mut().settings.solc.output_selection =
        OutputSelection::default_output_selection();
    // Every part analyzes this library again, so its warning tests the diagnostic merge.
    project
        .add_source(
            "Shared",
            format!(
                r"
    // SPDX-License-Identifier: MIT
    pragma solidity {pragma};
    library Shared {{
        function id(uint256 x) internal pure returns (uint256) {{
            uint256 unused;
            return x;
        }}
    }}
   "
            ),
        )
        .unwrap();
    for i in 0..2 * OutputSelection::MIN_FILES_PER_PART {
        project
            .add_source(
                &format!("C{i}"),
                format!(
                    r#"
    // SPDX-License-Identifier: MIT
    pragma solidity {pragma};
    import "./Shared.sol";
    contract C{i} {{
        function f() public pure returns (uint256) {{
            return Shared.id({i});
        }}
    }}
   "#
                ),
            )
            .unwrap();
    }

    project.project_mut().set_solc_jobs(1);
    let whole = project.compile().unwrap();
    whole.assert_success();
    let artifacts = |output: &ProjectCompileOutput| {
        output
            .artifacts()
            .map(|(name, artifact)| (name, serde_json::to_string(artifact).unwrap()))
            .collect::<BTreeMap<_, _>>()
    };
    let whole_artifacts = artifacts(&whole);
    assert_eq!(whole_artifacts.len(), 2 * OutputSelection::MIN_FILES_PER_PART + 1);
    assert!(whole.artifacts().all(|(_, artifact)| artifact.get_bytecode_bytes().is_some()));
    let whole_errors = whole.output().errors.clone();
    assert_eq!(whole_errors.len(), 1, "{whole_errors:?}");

    fs::remove_dir_all(&project.paths().artifacts).unwrap();
    fs::remove_file(project.cache_path()).unwrap();
    project.project_mut().set_solc_jobs(4);
    let parts = project.compile().unwrap();
    parts.assert_success();
    assert!(!parts.is_unchanged());
    assert_eq!(artifacts(&parts), whole_artifacts);
    assert_eq!(parts.output().errors, whole_errors);
}

// Solc loads imports that the input does not list from disk, and a `*` file key selects their
// outputs too.
#[test]
fn can_compile_split_output_selection_with_unlisted_import() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonicalize(dir.path()).unwrap();
    fs::write(
        root.join("Dependency.sol"),
        "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.10;\ncontract Dependency {}\n",
    )
    .unwrap();
    let sources = (0..2 * OutputSelection::MIN_FILES_PER_PART)
        .map(|i| {
            let source = format!(
                "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.10;\nimport \"Dependency.sol\";\ncontract C{i} is Dependency {{}}\n"
            );
            (PathBuf::from(format!("C{i}.sol")), Source::new(source))
        })
        .collect();
    let settings = Settings {
        output_selection: OutputSelection::common_output_selection(["abi".to_string()]),
        ..Default::default()
    };
    let mut settings = SolcSettings { settings, ..Default::default() };
    settings.cli_settings.base_path = Some(root.clone());
    settings.cli_settings.allow_paths = BTreeSet::from([root]);
    let svm_solc = Solc::find_or_install(&Version::new(0, 8, 28)).unwrap();
    let solc = SolcCompiler::Specific(svm_solc.clone());
    let input = SolcVersionedInput::build(
        sources,
        settings,
        SolcLanguage::Solidity,
        Version::new(0, 8, 28),
    );

    let whole = solc.compile(&input).unwrap();
    assert!(whole.errors.is_empty(), "{:?}", whole.errors);
    assert_eq!(whole.contracts.len(), 2 * OutputSelection::MIN_FILES_PER_PART + 1);
    let parts = solc.compile_with_jobs(&input, 2).unwrap();
    assert_eq!(parts.errors, whole.errors);
    assert_eq!(parts.sources, whole.sources);
    assert_eq!(parts.contracts, whole.contracts);

    // A binary given by path may be another compiler that reports a solc version, which compiles
    // the whole input in one run.
    #[cfg(unix)]
    {
        // The script finds its files next to itself, so no path is quoted in its source.
        let wrapper_dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&svm_solc.solc, wrapper_dir.path().join("real-solc")).unwrap();
        let wrapper = wrapper_dir.path().join("solc");
        fs::write(
            &wrapper,
            "#!/bin/sh\ndir=$(dirname \"$0\")\ncase \"$*\" in\n*--standard-json*) echo run >> \"$dir/runs.log\";;\nesac\nexec \"$dir/real-solc\" \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let wrapped = SolcCompiler::Specific(Solc::new(&wrapper).unwrap());
        let output = wrapped.compile_with_jobs(&input, 2).unwrap();
        assert_eq!(output.contracts, whole.contracts);
        let runs = fs::read_to_string(wrapper_dir.path().join("runs.log")).unwrap();
        assert_eq!(runs.lines().count(), 1);
    }
}

// solc reports error 2449 ("Definition of base has to precede definition of derived contract")
// for an import cycle that it enters at another file than for the whole input, which depends on
// the files the output selection requests. The split must not turn a clean whole input into a
// failed compile.
#[test]
fn can_compile_split_output_selection_with_import_cycle() {
    // Padding makes these two the heaviest files, so the partition puts them in different parts.
    let padding = "/".repeat(4096);
    let mut sources = Sources::from([
        (
            PathBuf::from("A.sol"),
            Source::new(format!(
                "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.10;\nimport {{B}} from \"./B.sol\";\ninterface A is B {{ function a() external; }}\n// {padding}\n"
            )),
        ),
        (
            PathBuf::from("B.sol"),
            Source::new(format!(
                "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.10;\nimport {{A}} from \"./A.sol\";\ninterface B {{ function b() external view returns (A); }}\n// {padding}/\n"
            )),
        ),
    ]);
    for i in 0..2 * OutputSelection::MIN_FILES_PER_PART {
        let source = format!(
            "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.10;\nimport {{B}} from \"./B.sol\";\ncontract C{i} {{ B public b; }}\n"
        );
        sources.insert(PathBuf::from(format!("C{i}.sol")), Source::new(source));
    }
    let settings = Settings {
        output_selection: OutputSelection::common_output_selection(["abi".to_string()]),
        ..Default::default()
    };
    let settings = SolcSettings { settings, ..Default::default() };
    let compiler = Solc::find_or_install(&Version::new(0, 8, 28)).unwrap();
    let solc = SolcCompiler::Specific(compiler.clone());
    let input = SolcVersionedInput::build(
        sources,
        settings,
        SolcLanguage::Solidity,
        Version::new(0, 8, 28),
    );

    let whole = solc.compile(&input).unwrap();
    assert!(whole.errors.is_empty(), "{:?}", whole.errors);
    assert_eq!(whole.contracts.len(), 2 * OutputSelection::MIN_FILES_PER_PART + 2);
    // A part can enter the cycle out of order on its own, which requesting every file of the
    // whole input for a contract that cannot exist repairs, so the whole input is not compiled
    // again.
    let mut out_of_order = 0;
    for mut part in input.input.split(2).unwrap() {
        let output = compiler.compile(&part).unwrap();
        if output.errors.iter().any(|error| error.error_code == Some(2449)) {
            out_of_order += 1;
            for file in input.input.settings.output_selection.0.keys() {
                part.settings
                    .output_selection
                    .0
                    .entry(file.clone())
                    .or_insert_with(|| [("-".to_string(), vec![])].into());
            }
            let output = compiler.compile(&part).unwrap();
            assert!(output.errors.is_empty(), "{:?}", output.errors);
        }
    }
    assert_eq!(out_of_order, 1);
    let parts = solc.compile_with_jobs(&input, 2).unwrap();
    assert_eq!(parts.errors, whole.errors);
    assert_eq!(parts.sources, whole.sources);
    assert_eq!(parts.contracts, whole.contracts);
}
