use crate::utils::{generate_large_init_contract, generate_large_runtime_contract};
use foundry_compilers::artifacts::{BytecodeHash, EvmVersion};
use foundry_config::{CompilationRestrictions, SettingsOverrides, SolidityErrorCode};
use foundry_test_utils::{
    TestProject, forgetest, forgetest_init, snapbox::IntoData, str, util::OutputExt,
};
use globset::Glob;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(unix)]
use anvil::{NodeConfig, spawn};
#[cfg(unix)]
use foundry_config::ExternalCompiler;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git").current_dir(root).args(args).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn add_local_submodule(root: &Path, path: &str) -> String {
    let source = root.join("lib/forge-std");
    let output = Command::new("git")
        .current_dir(root)
        .args(["-c", "protocol.file.allow=always", "submodule", "add", "--"])
        .arg(source)
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    git(&root.join(path), &["rev-parse", "HEAD"])
}

#[cfg(unix)]
#[forgetest]
async fn external_compiler_builds_and_caches_native_project(prj: _, cmd: _) {
    let native = prj.root().join("native");
    fs::create_dir_all(native.join("src")).unwrap();
    fs::write(native.join("fe.toml"), "[ingot]\nname = \"app\"\nversion = \"1.0.0\"\n").unwrap();
    fs::write(native.join("src/lib.fe"), "pub contract Counter {}\n").unwrap();
    fs::write(native.join("src/other.fe"), "pub contract Other {}\n").unwrap();

    let adapter = prj.root().join("adapter.sh");
    fs::write(
        &adapter,
        r#"#!/bin/sh
read -r initialize
printf '%s\n' '{"id":1,"result":{"protocol":"1.0"}}'
read -r discover
app='{"id":"app","compiler":{"name":"fe","version":"26.3.0"},"inputs":["native/fe.toml","native/src/lib.fe"],"capabilities":["build/1"],"effectiveSettings":{"optimization":"s"},"cacheable":true}'
other='{"id":"other","compiler":{"name":"fe","version":"26.3.0"},"inputs":["native/src/other.fe"],"capabilities":["build/1"],"cacheable":true}'
case "$discover" in
    *'.sol'*) units='' ;;
    *'lib.fe'*) units="$app" ;;
    *) units="$app"; [ ! -e native/src/other.fe ] || units="$app,$other" ;;
esac
printf '{"id":2,"result":{"units":[%s]}}\n' "$units"
id=3
while read -r compile; do
    source=lib.fe; name=Counter
    case "$compile" in *'"unit":"other"'*) source=other.fe; name=Other ;; esac
    : > "$0.compiled"
    diagnostics='[]'
    if [ -e "$0.warning" ]; then
        diagnostics='[{"severity":"warning","message":"fixture warning"}]'
    fi
    printf '%s\n' "{\"id\":$id,\"result\":{\"diagnostics\":$diagnostics,\"artifacts\":[{\"source\":\"native/src/$source\",\"name\":\"$name\",\"metadata\":{\"language\":\"Fe\"},\"contract\":{\"abi\":[{\"type\":\"function\",\"name\":\"run\",\"inputs\":[],\"outputs\":[],\"stateMutability\":\"nonpayable\"},{\"type\":\"function\",\"name\":\"testExternalArtifactIsDeployable\",\"inputs\":[],\"outputs\":[],\"stateMutability\":\"nonpayable\"}],\"evm\":{\"bytecode\":{\"object\":\"0x6001600c60003960016000f300\"},\"deployedBytecode\":{\"object\":\"0x00\"}}}},{\"source\":\"native/src/$source\",\"name\":\"CreationOnly\",\"sourceId\":1,\"contract\":{\"evm\":{\"bytecode\":{\"object\":\"0x00\"}}}}]}}"
    id=$((id + 1))
done
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&adapter).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&adapter, permissions).unwrap();
    prj.update_config(|config| {
        config.external_compilers.push(ExternalCompiler {
            id: "fixture".to_string(),
            command: adapter.clone(),
            args: Vec::new(),
            roots: vec!["native".into()],
            settings: [("optimization".to_string(), "s".into())].into_iter().collect(),
        });
    });

    let output = cmd.forge_fuse().args(["build", "native", "--json"]).assert_success();
    let build_json: serde_json::Value =
        serde_json::from_slice(&output.get_output().stdout).unwrap();
    let external_source = native.join("src/lib.fe");
    let counter = &build_json["contracts"][external_source.to_string_lossy().as_ref()]["Counter"]
        [0]["contract"];
    assert_eq!(counter["abi"][0]["name"], "run");
    assert_eq!(counter["evm"]["bytecode"]["object"], "6001600c60003960016000f300");

    let builtin = prj.add_source("Builtin.sol", "contract Builtin {}");
    let output = cmd.forge_fuse().args(["build", "--json", "--force"]).assert_success();
    let build_json: serde_json::Value =
        serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert!(
        !build_json["contracts"][external_source.to_string_lossy().as_ref()]["Counter"].is_null()
    );
    assert!(!build_json["contracts"][builtin.to_string_lossy().as_ref()]["Builtin"].is_null());

    let invoked = adapter.with_extension("sh.compiled");
    assert!(invoked.exists());
    let artifact = prj.root().join("out/.external/fixture/app/native/src/lib.fe/Counter.json");
    let artifact_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&artifact).unwrap()).unwrap();
    assert_eq!(artifact_json["bytecode"]["object"], "0x6001600c60003960016000f300");
    assert_eq!(artifact_json["rawMetadata"], r#"{"language":"Fe"}"#);

    let retained_cache = prj.root().join("cache/external-compilers/fixture/other.json");
    let retained_artifact =
        prj.root().join("out/.external/fixture/other/native/src/other.fe/Other.json");
    let cache_before = fs::read(&retained_cache).unwrap();
    let artifact_before = fs::read(&retained_artifact).unwrap();
    fs::remove_file(&invoked).unwrap();
    cmd.forge_fuse().args(["build", "native/src/lib.fe"]).assert_success();
    assert_eq!(fs::read(&retained_cache).unwrap(), cache_before);
    assert_eq!(fs::read(&retained_artifact).unwrap(), artifact_before);
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().args(["test", "--list"]).assert_success();
    cmd.forge_fuse().arg("build").assert_success();
    assert!(!invoked.exists(), "switching Forge commands unexpectedly recompiled the units");
    assert_eq!(fs::read(&retained_cache).unwrap(), cache_before);
    assert_eq!(fs::read(&retained_artifact).unwrap(), artifact_before);

    // `script --no-compile` reports stale external units with stale built-in sources instead of
    // compiling them.
    let lib = fs::read_to_string(&external_source).unwrap();
    fs::write(&external_source, format!("{lib}\n")).unwrap();
    let builtin_source = fs::read_to_string(&builtin).unwrap();
    fs::write(&builtin, format!("{builtin_source}\n")).unwrap();
    cmd.forge_fuse()
        .args(["script", "src/Builtin.sol", "--no-compile"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: compilation disabled by --no-compile; sources need compiling:
native/fe.toml
native/src/lib.fe
src/Builtin.sol

"#]]);
    assert!(!invoked.exists());
    fs::write(&external_source, lib).unwrap();
    fs::write(&builtin, builtin_source).unwrap();

    fs::remove_file(native.join("src/other.fe")).unwrap();
    let read_only_commands = [
        vec!["inspect", "native/src/lib.fe:Counter", "abi"],
        vec!["inspect", "native/src/lib.fe:Counter", "artifact"],
        vec!["inspect", "native/src/lib.fe:Counter", "bytecode"],
        vec!["inspect", "native/src/lib.fe:Counter", "deployedBytecode"],
        vec!["test", "--list"],
        vec!["selectors", "list"],
        vec!["selectors", "find", "c0406226"],
        vec!["selectors", "collision", "Counter", "Counter"],
        vec!["selectors", "collision", "Counter", "Counter", "--extra-output", "metadata"],
    ];
    let counter_before = fs::read(&artifact).unwrap();
    for build_info in [false, true] {
        prj.update_config(|config| config.build_info = build_info);
        for args in &read_only_commands {
            cmd.forge_fuse().args(args).assert_success();
            assert!(!invoked.exists(), "read-only command recompiled cached units: {args:?}");
            assert_eq!(fs::read(&retained_cache).unwrap(), cache_before);
            assert_eq!(fs::read(&retained_artifact).unwrap(), artifact_before);
            assert_eq!(fs::read(&artifact).unwrap(), counter_before);
        }
    }
    prj.update_config(|config| config.build_info = false);
    cmd.forge_fuse().arg("build").assert_success();
    assert!(!retained_cache.exists(), "complete discovery retained a stale cache entry");
    assert!(!retained_artifact.exists(), "complete discovery retained a stale artifact");

    fs::write(native.join("src/lib.fe"), "pub contract Counter { pub fn value() -> u256 { 1 } }\n")
        .unwrap();
    cmd.forge_fuse().arg("build").assert_success();
    assert!(invoked.exists(), "source change did not invalidate external compiler cache");

    fs::remove_dir_all(prj.root().join("out/.external")).unwrap();
    fs::remove_dir_all(prj.root().join("cache/external-compilers")).unwrap();
    prj.update_config(|config| config.build_info = true);
    for args in &read_only_commands {
        fs::remove_file(&invoked).unwrap();
        cmd.forge_fuse().args(args).assert_success();
        assert!(invoked.exists(), "read-only command did not compile an uncached unit: {args:?}");
        assert!(!prj.root().join("out/.external").exists());
        assert!(!prj.root().join("cache/external-compilers").exists());
    }
    cmd.forge_fuse().arg("build").assert_success();
    let cache = prj.root().join("cache/external-compilers/fixture/app.json");
    let cache_before = fs::read(&cache).unwrap();
    fs::remove_dir_all(prj.root().join("out/.external")).unwrap();
    fs::remove_file(&invoked).unwrap();
    for args in &read_only_commands {
        cmd.forge_fuse().args(args).assert_success();
        assert!(!invoked.exists(), "read-only command did not reuse the external cache: {args:?}");
        assert!(!prj.root().join("out/.external").exists());
        assert_eq!(fs::read(&cache).unwrap(), cache_before);
    }

    prj.update_config(|config| config.build_info = false);
    cmd.forge_fuse().args(["bind", "--select", "^Counter$"]).assert_success();
    assert!(prj.root().join("out/bindings/src/counter.rs").is_file());
    let (_api, handle) = spawn(NodeConfig::test()).await;
    cmd.forge_fuse()
        .args([
            "create",
            "native/src/lib.fe:Counter",
            "--rpc-url",
            &handle.http_endpoint(),
            "--unlocked",
            "--from",
            &handle.dev_accounts().next().unwrap().to_string(),
            "--broadcast",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[..]
Deployer: [..]
Deployed to: [..]
[TX_HASH]

"#]]);

    let output = cmd.forge_fuse().args(["selectors", "list", "--no-group"]).assert_success();
    assert!(output.get_output().stdout_lossy().contains("run()"));
    cmd.forge_fuse().args(["script", "native/src/lib.fe:Counter"]).assert_success();

    prj.add_script(
        "UseExternal.s.sol",
        r#"interface Vm {
    function getCode(string calldata artifact) external returns (bytes memory);
}

contract UseExternal {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        bytes memory code = vm.getCode("Counter");
        address deployed;
        assembly ("memory-safe") {
            deployed := create(0, add(code, 0x20), mload(code))
        }
        require(deployed != address(0) && deployed.code.length == 1);
    }
}
"#,
    );
    fs::remove_dir_all(prj.root().join("out/.external")).unwrap();
    fs::remove_dir_all(prj.root().join("cache/external-compilers")).unwrap();
    cmd.forge_fuse().args(["script", "script/UseExternal.s.sol:UseExternal"]).assert_success();

    cmd.forge_fuse()
        .args(["test", "--list", "--json"])
        .assert_success()
        .stdout_eq(str![[r#"{}"#]].is_json());

    fs::create_dir_all(prj.root().join("test")).unwrap();
    fs::write(
        prj.root().join("test/ExternalArtifact.t.sol"),
        r#"pragma solidity >=0.8.0;

interface Vm {
    function getCode(string calldata artifact) external returns (bytes memory);
}

contract ExternalArtifactTest {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testExternalArtifactIsDeployable() public {
        bytes memory code = vm.getCode("Counter");
        address deployed;
        assembly ("memory-safe") {
            deployed := create(0, add(code, 0x20), mload(code))
        }
        require(deployed != address(0) && deployed.code.length == 1);
    }
}
"#,
    )
    .unwrap();
    fs::remove_dir_all(prj.root().join("out/.external")).unwrap();
    fs::remove_dir_all(prj.root().join("cache/external-compilers")).unwrap();
    cmd.forge_fuse()
        .args(["test", "--match-test", "testExternalArtifactIsDeployable"])
        .assert_success();

    for _ in 0..2 {
        cmd.forge_fuse().args(["coverage", "--report", "lcov"]).assert_success();
    }
    let coverage = fs::read_to_string(prj.root().join("lcov.info")).unwrap();
    assert!(coverage.contains("SF:script/UseExternal.s.sol"), "{coverage}");
    assert!(!coverage.contains("native/"));

    let adapter_script = fs::read_to_string(&adapter).unwrap();
    fs::write(
        &adapter,
        adapter_script.replacen(r#"["build/1"]"#, r#"["build/1","forge-tests/1"]"#, 1),
    )
    .unwrap();
    cmd.forge_fuse().args(["test", "--match-contract", "^Counter$"]).assert_success().stdout_eq(
        str![[r#"
[..]

Ran 1 test for native/src/lib.fe:Counter
[PASS] testExternalArtifactIsDeployable() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]],
    );
    let listing = r#"{"native/src/lib.fe":{"Counter":["testExternalArtifactIsDeployable"]}}"#;
    cmd.forge_fuse()
        .args(["test", "--list", "--json", "--match-path", "native/**"])
        .assert_json_stdout(listing);

    // Only the external compiler has inputs. Falling back to the project would compile Excluded.
    let excluded = prj.add_test("Excluded.t.sol", "contract Excluded {");
    prj.create_file(
        "cache/test-failures",
        r#"{"version":1,"failures":[
            {"contract":"native/src/lib.fe:Counter","test":"testExternalArtifactIsDeployable"}
        ]}"#,
    );
    let rerun = || {
        let mut cmd = prj.forge_command();
        cmd.env("FOUNDRY_SRC", "empty");
        cmd.env("FOUNDRY_SCRIPT", "native");
        cmd.args(["test", "--rerun", "--json", "--match-path", "native/**", "--mc", "^Counter$"]);
        cmd
    };
    rerun().arg("--list").assert_json_stdout(listing);
    rerun().assert_json_stdout(
        r#"{"native/src/lib.fe:Counter":{
        "test_results":{"testExternalArtifactIsDeployable()":{"status":"Success","...":"{...}"}},
        "...":"{...}"
    }}"#,
    );
    fs::remove_file(excluded).unwrap();

    cmd.forge_fuse()
        .args(["coverage", "--report", "lcov", "--match-contract", "^Counter$"])
        .assert_success()
        .stdout_eq(str![[r#"
[..]
Analysing contracts...
Running tests...

Ran 1 test for native/src/lib.fe:Counter
[PASS] testExternalArtifactIsDeployable() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)
Wrote LCOV report.

"#]]);
    for name in ["Counter.V1", "Counter-V1"] {
        fs::write(&adapter, adapter_script.replace("name=Counter", &format!("name={name}")))
            .unwrap();
        cmd.forge_fuse().arg("build").assert_failure().stderr_eq(format!(
            "Error: external compiler contract name must contain only ASCII letters, digits, or underscores: {name}\n"
        ));
    }
    fs::write(&adapter, adapter_script.replace("source=lib.fe", "source=missing.fe")).unwrap();
    cmd.forge_fuse().arg("build").assert_failure().stderr_eq(str![[r#"
Error: failed to canonicalize [..]/native/src/missing.fe

Context:
- [..]

"#]]);
    fs::write(&adapter, &adapter_script).unwrap();

    let warning = adapter.with_extension("sh.warning");
    fs::write(&warning, "").unwrap();
    fs::remove_dir_all(prj.root().join("cache/external-compilers")).unwrap();
    cmd.forge_fuse().args(["build", "--deny", "warnings"]).assert_failure();
    cmd.forge_fuse().args(["build", "--deny", "never"]).assert_success();
    fs::remove_file(&invoked).unwrap();
    cmd.forge_fuse().args(["build", "--deny", "warnings"]).assert_failure();
    assert!(!invoked.exists(), "cached diagnostics unexpectedly recompiled the external unit");

    fs::remove_file(warning).unwrap();
    for malformed in [false, true] {
        if malformed {
            fs::write(&cache, "not json").unwrap();
            cmd.forge_fuse().arg("build").assert_failure();
        }
        cmd.forge_fuse().arg("clean").assert_success().stderr_eq("");
        assert!(!prj.root().join("out/.external").exists());
        assert!(!prj.root().join("cache/external-compilers").exists());
        cmd.forge_fuse().arg("build").assert_success();
        assert!(invoked.exists(), "clean retained the external compiler cache");
        fs::remove_file(&invoked).unwrap();
    }
    for args in &read_only_commands {
        prj.update_config(|config| config.force = true);
        cmd.forge_fuse().args(args).assert_success();
        assert!(!prj.root().join("out/.external").exists());
        assert!(!prj.root().join("cache/external-compilers").exists());
        prj.update_config(|config| config.force = false);
        cmd.forge_fuse().arg("build").assert_success();
    }

    cmd.forge_fuse().arg("clean").assert_success();
    let external = tempfile::tempdir().unwrap();
    let sentinel = external.path().join("keep");
    fs::write(&sentinel, "unchanged").unwrap();
    fs::create_dir_all(prj.root().join("cache")).unwrap();
    symlink(external.path(), prj.root().join("cache/external-compilers")).unwrap();
    cmd.forge_fuse().arg("clean").assert_success().stderr_eq("");
    assert!(prj.root().join("cache/external-compilers").symlink_metadata().is_err());
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "unchanged");

    for (response, error) in [
        ("", "adapter exited before responding to `initialize`"),
        (
            r#"{"id":1,"result":{"protocol":"2.0"}}"#,
            "external compiler `fixture` selected unsupported protocol `2.0`",
        ),
    ] {
        fs::write(&adapter, format!(
            "#!/bin/sh\nread -r initialize\nprintf '%s\\n' 'native compiler diagnostic' >&2\nprintf '%s' '{response}'\n"
        )).unwrap();
        cmd.forge_fuse().arg("build").assert_failure().stderr_eq(format!(
            "Error: adapter stderr: native compiler diagnostic\n\nContext:\n- {error}\n"
        ));
    }
}

#[cfg(unix)]
#[forgetest]
fn local_compiler_runs_without_warning(prj: _, cmd: _) {
    let solc = prj.root().join("payload");
    let invoked = prj.root().join("payload.invoked");
    fs::write(
        &solc,
        r#"#!/bin/sh
touch "$0.invoked"
if [ "$1" = "--version" ]; then
    echo "solc, the solidity compiler commandline interface"
    echo "Version: 0.8.35+commit.69074fbd"
    exit 0
fi
exit 1
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&solc).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&solc, permissions).unwrap();
    prj.add_source("Contract", "contract Contract {}");
    prj.update_config(|config| {
        config.solc = Some(foundry_config::SolcReq::Local(solc.clone()));
    });

    let output = cmd.arg("build").assert_failure();
    let stderr = output.get_output().stderr_lossy();
    assert!(!stderr.contains("configured to use a local compiler executable"), "{stderr}");
    assert!(invoked.exists(), "local compiler did not run");
}

#[forgetest]
fn project_dotenv_loads_without_warning(prj: _, cmd: _) {
    fs::write(prj.root().join(".env"), "FOUNDRY_SRC=dotenv-src").unwrap();

    let output = cmd.args(["config", "--json"]).assert_success();
    let stderr = output.get_output().stderr_lossy();
    assert!(!stderr.contains("Warning: loading project dotenv"), "{stderr}");
    let config: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(config["src"], "dotenv-src");
}

#[forgetest]
#[cfg(unix)]
fn can_build_physical_and_symlinked_dependency_configs(prj: _, cmd: _) {
    let external = tempfile::tempdir().unwrap();
    let physical = prj.root().join("lib/linked");
    let linked = external.path().join("cache/actual-package");
    let write_dependency = |dependency: &std::path::Path| {
        fs::create_dir_all(dependency.join("custom-source")).unwrap();
        fs::create_dir_all(dependency.join("vendor/inner/src")).unwrap();
        fs::create_dir_all(dependency.join("vendor/file/src")).unwrap();
        fs::write(
            dependency.join("foundry.toml"),
            format!(
                r#"
[profile.default]
src = "custom-source"
remappings = ["{}:special-alias/=vendor/inner/src/"]
"#,
                prj.root().display()
            ),
        )
        .unwrap();
        fs::write(
            dependency.join("remappings.txt"),
            format!("{}:file-alias/=vendor/file/src/\n", prj.root().display()),
        )
        .unwrap();
        fs::write(
            dependency.join("custom-source/Dep.sol"),
            r#"
pragma solidity >=0.8.0;

import {Thing} from "special-alias/Thing.sol";
import {FromFile} from "file-alias/FromFile.sol";

contract Dep is Thing, FromFile {}
"#,
        )
        .unwrap();
        fs::write(
            dependency.join("vendor/inner/src/Thing.sol"),
            r#"
pragma solidity >=0.8.0;

contract Thing {}
"#,
        )
        .unwrap();
        fs::write(
            dependency.join("vendor/file/src/FromFile.sol"),
            r#"
pragma solidity >=0.8.0;

contract FromFile {}
"#,
        )
        .unwrap();
    };

    write_dependency(&physical);
    write_dependency(&linked);
    prj.add_lib("special-alias/src/Thing.sol", "contract RootThing {}");
    prj.add_lib("file-alias/src/FromFile.sol", "contract RootFromFile {}");
    prj.add_lib(
        "sibling/src/Sibling.sol",
        r#"
import {RootThing} from "special-alias/Thing.sol";
import {RootFromFile} from "file-alias/FromFile.sol";

contract Sibling is RootThing, RootFromFile {}
"#,
    );
    prj.add_raw_source(
        "Root.sol",
        r#"
pragma solidity >=0.8.0;

import {Dep} from "linked/Dep.sol";
import {RootThing} from "special-alias/Thing.sol";
import {RootFromFile} from "file-alias/FromFile.sol";
import {Sibling} from "sibling/Sibling.sol";

contract Root is Dep, Sibling {}
"#,
    );

    let remappings = str![[r#"
lib/linked/:special-alias/=lib/linked/vendor/inner/src/
lib/linked/:file-alias/=lib/linked/vendor/file/src/
file-alias/=lib/file-alias/src/
linked/=lib/linked/custom-source/
sibling/=lib/sibling/src/
special-alias/=lib/special-alias/src/

"#]];
    cmd.arg("remappings").assert_success().stdout_eq(remappings.clone());
    cmd.forge_fuse().arg("build").assert_success();

    fs::remove_dir_all(&physical).unwrap();
    symlink(&linked, &physical).unwrap();
    cmd.forge_fuse().arg("clean").assert_success();
    cmd.forge_fuse().arg("remappings").assert_success().stdout_eq(remappings);
    cmd.forge_fuse().arg("build").assert_success();
}

#[forgetest]
#[cfg(unix)]
fn can_build_symlinked_dependency_with_existing_standard_source(prj: _, cmd: _) {
    let external = tempfile::tempdir().unwrap();
    let dependency = external.path().join("dependency");
    fs::create_dir_all(dependency.join("src")).unwrap();
    fs::write(dependency.join("foundry.toml"), "[profile.default]\nsrc = \"src\"\n").unwrap();
    fs::write(dependency.join("src/Dep.sol"), "pragma solidity >=0.8.0; contract Dep {}\n")
        .unwrap();
    prj.update_config(|config| config.libs = vec!["node_modules".into()]);
    fs::create_dir_all(prj.root().join("node_modules")).unwrap();
    symlink(&dependency, prj.root().join("node_modules/linked")).unwrap();
    prj.add_raw_source(
        "Root.sol",
        r#"
pragma solidity >=0.8.0;

import {Dep} from "linked/src/Dep.sol";

contract Root is Dep {}
"#,
    );

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
linked/=node_modules/linked/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
}

#[forgetest]
#[cfg(unix)]
fn can_build_multiple_aliases_to_symlinked_dependency_config(prj: _, cmd: _) {
    let external = tempfile::tempdir().unwrap();
    let dependency = external.path().join("dependency");
    fs::create_dir_all(dependency.join("custom-source")).unwrap();
    fs::write(dependency.join("foundry.toml"), "[profile.default]\nsrc = \"custom-source\"\n")
        .unwrap();
    fs::write(
        dependency.join("custom-source/Dep.sol"),
        "pragma solidity >=0.8.0; contract Dep {}\n",
    )
    .unwrap();
    symlink(&dependency, prj.root().join("lib/a-alias")).unwrap();
    symlink(&dependency, prj.root().join("lib/z-alias")).unwrap();
    prj.add_raw_source(
        "Root.sol",
        r#"
pragma solidity >=0.8.0;

import {Dep as ADep} from "a-alias/Dep.sol";
import {Dep as ZDep} from "z-alias/Dep.sol";

contract Root {
    ADep private a;
    ZDep private z;
}
"#,
    );

    cmd.arg("remappings").assert_success().stdout_eq(str![[r#"
a-alias/=lib/a-alias/custom-source/
z-alias/=lib/z-alias/custom-source/

"#]]);
    cmd.forge_fuse().arg("build").assert_success();
}

#[forgetest_init]
fn can_parse_build_filters(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.clear();

    cmd.args(["build", "--names", "--skip", "tests", "scripts"]).assert_success().stdout_eq(str![
        [r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
  compiler version: [..]
    - Counter

"#]
    ]);
}

#[forgetest]
fn throws_on_conflicting_args(prj: _, cmd: _) {
    prj.clear();

    cmd.args(["compile", "--format-json", "--quiet"]).assert_failure().stderr_eq(str![[r#"
error: the argument '--json' cannot be used with '--quiet'

Usage: forge[..] build --json [PATHS]...

For more information, try '--help'.

"#]]);
}

#[forgetest]
fn disallow_linked_libraries(prj: _, cmd: _) {
    prj.add_source(
        "Lib.sol",
        r#"
library Lib {
    function foo() public pure returns (uint256) {
        return 1;
    }
}
"#,
    );
    prj.add_source(
        "Consumer.sol",
        r#"
import "./Lib.sol";

contract Consumer {
    function bar() public pure returns (uint256) {
        return Lib.foo();
    }
}
"#,
    );

    cmd.args(["build", "--disallow-linked-libraries"]).assert_failure().stderr_eq(str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]]);
}

#[forgetest]
fn disallow_linked_libraries_succeeds_without_libs(prj: _, cmd: _) {
    prj.add_source(
        "Plain.sol",
        r#"
contract Plain {
    function foo() public pure returns (uint256) {
        return 1;
    }
}
"#,
    );

    cmd.args(["build", "--disallow-linked-libraries"]).assert_success();
}

#[forgetest]
fn disallow_linked_libraries_succeeds_with_internal_library(prj: _, cmd: _) {
    prj.add_source(
        "InternalLib.sol",
        r#"
library InternalLib {
    function foo() internal pure returns (uint256) {
        return 1;
    }
}
"#,
    );
    prj.add_source(
        "Consumer.sol",
        r#"
import "./InternalLib.sol";

contract Consumer {
    function bar() public pure returns (uint256) {
        return InternalLib.foo();
    }
}
"#,
    );

    cmd.args(["build", "--disallow-linked-libraries"]).assert_success();
}

#[forgetest]
fn disallow_linked_libraries_via_config(prj: _, cmd: _) {
    prj.add_source(
        "Lib.sol",
        r#"
library Lib {
    function foo() public pure returns (uint256) {
        return 1;
    }
}
"#,
    );
    prj.add_source(
        "Consumer.sol",
        r#"
import "./Lib.sol";

contract Consumer {
    function bar() public pure returns (uint256) {
        return Lib.foo();
    }
}
"#,
    );
    prj.update_config(|config| config.allow_linked_libraries = false);

    cmd.arg("build").assert_failure().stderr_eq(str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]]);
}

#[forgetest]
fn disallow_linked_libraries_multiple_violations(prj: _, cmd: _) {
    prj.add_source(
        "Lib.sol",
        r#"
library Lib {
    function foo() public pure returns (uint256) {
        return 1;
    }
}
"#,
    );
    prj.add_source(
        "Consumer1.sol",
        r#"
import "./Lib.sol";

contract Consumer1 {
    function bar() public pure returns (uint256) {
        return Lib.foo();
    }
}
"#,
    );
    prj.add_source(
        "Consumer2.sol",
        r#"
import "./Lib.sol";

contract Consumer2 {
    function baz() public pure returns (uint256) {
        return Lib.foo();
    }
}
"#,
    );

    cmd.args(["build", "--disallow-linked-libraries"]).assert_failure().stderr_eq(str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer1.sol:Consumer1 links src/Lib.sol:Lib
  src/Consumer2.sol:Consumer2 links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]]);
}

// tests that json is printed when --format-json is passed
#[forgetest]
fn compile_json(prj: _, cmd: _) {
    prj.add_source(
        "jsonError",
        r"
contract Dummy {
    uint256 public number;
    function something(uint256 newNumber) public {
        number = newnumber; // error here
    }
}
",
    );

    let expected = str![[r#"
{
  "errors": [
    {
      "sourceLocation": {
        "file": "src/jsonError.sol",
        "start": 184,
        "end": 193
      },
      "type": "DeclarationError",
      "component": "general",
      "severity": "error",
      "errorCode": "7576",
      "message": "Undeclared identifier. Did you mean \"newNumber\"?",
      "formattedMessage": "DeclarationError: Undeclared identifier. Did you mean \"newNumber\"?\n [FILE]:7:18:\n  |\n7 |         number = newnumber; // error here\n  |                  ^^^^^^^^^\n\n"
    }
  ],
  "sources": {},
  "contracts": {},
  "build_infos": "{...}"
}
"#]]
    .is_json();

    cmd.args(["compile", "--format-json"])
        .assert_failure()
        .stderr_eq("")
        .stdout_eq(expected.clone());
    cmd.forge_fuse()
        .args(["compile", "--format-json", "--sizes"])
        .assert_failure()
        .stderr_eq("")
        .stdout_eq(expected);
}

#[forgetest]
fn initcode_size_exceeds_limit(prj: _, cmd: _) {
    prj.add_source("LargeContract.sol", generate_large_init_contract(50_000).as_str());
    cmd.args(["build", "--sizes"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

╭---------------+------------------+-------------------+--------------------+---------------------╮
| Contract      | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
+=================================================================================================+
| LargeContract | 62               | 50,125            | 24,514             | -973                |
╰---------------+------------------+-------------------+--------------------+---------------------╯


"#]]);

    cmd.forge_fuse()
        .args(["build", "--sizes", "--quiet"])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(str![[r#"
Error: some contracts exceed the initcode size limit (EIP-3860: 49152 bytes)

"#]]);

    cmd.forge_fuse().args(["build", "--sizes", "--json"]).assert_failure().stdout_eq(
        str![[r#"
{
  "LargeContract": {
    "runtime_size": 62,
    "init_size": 50125,
    "runtime_margin": 24514,
    "init_margin": -973
  }
}
"#]]
        .is_json(),
    );

    cmd.forge_fuse().args(["build", "--sizes", "--md"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

| Contract      | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
|---------------|------------------|-------------------|--------------------|---------------------|
| LargeContract | 62               | 50,125            | 24,514             | -973                |


"#]]);

    // Ignore EIP-3860

    cmd.forge_fuse().args(["build", "--sizes", "--ignore-eip-3860"]).assert_success().stdout_eq(
        str![[r#"
No files changed, compilation skipped

╭---------------+------------------+-------------------+--------------------+---------------------╮
| Contract      | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
+=================================================================================================+
| LargeContract | 62               | 50,125            | 24,514             | -973                |
╰---------------+------------------+-------------------+--------------------+---------------------╯


"#]],
    );

    cmd.forge_fuse()
        .args(["build", "--sizes", "--ignore-eip-3860", "--json"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{
  "LargeContract": {
    "runtime_size": 62,
    "init_size": 50125,
    "runtime_margin": 24514,
    "init_margin": -973
  }
}
"#]]
            .is_json(),
        );

    cmd.forge_fuse()
        .args(["build", "--sizes", "--ignore-eip-3860", "--md"])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

| Contract      | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
|---------------|------------------|-------------------|--------------------|---------------------|
| LargeContract | 62               | 50,125            | 24,514             | -973                |


"#]]);
}

#[forgetest]
fn build_sizes_respects_configured_code_size_limit(prj: _, cmd: _) {
    prj.add_source("LargeContract.sol", generate_large_init_contract(50_000).as_str());
    prj.update_config(|config| {
        config.code_size_limit = Some(64_000);
    });

    cmd.args(["build", "--sizes", "--json"]).assert_success().stdout_eq(
        str![[r#"
{
  "LargeContract": {
    "runtime_size": 62,
    "init_size": 50125,
    "runtime_margin": 63938,
    "init_margin": 77875
  }
}
"#]]
        .is_json(),
    );
}

#[cfg(feature = "monad")]
#[forgetest]
fn build_sizes_respects_monad_network_code_size_limit(prj: _, cmd: _) {
    prj.add_source("LargeContract.sol", generate_large_init_contract(50_000).as_str());
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkConfigs::with_monad();
    });

    cmd.args(["build", "--sizes", "--json"]).assert_success().stdout_eq(
        str![[r#"
{
  "LargeContract": {
    "runtime_size": 62,
    "init_size": 50125,
    "runtime_margin": 131010,
    "init_margin": 212019
  }
}
"#]]
        .is_json(),
    );
}

#[forgetest]
fn build_sizes_respects_amsterdam_code_size_limits(prj: _, cmd: _) {
    prj.add_source("LargeContract.sol", generate_large_init_contract(50_000).as_str());
    prj.update_config(|config| {
        config.evm_version = EvmVersion::Amsterdam;
        config.experimental = true;
    });

    cmd.args(["build", "--sizes", "--json"]).assert_success().stdout_eq(
        str![[r#"
{
  "LargeContract": {
    "runtime_size": 76,
    "init_size": 50139,
    "runtime_margin": 65460,
    "init_margin": 80933
  }
}
"#]]
        .is_json(),
    );
}

// Solc 0.8.39 reports the Amsterdam code size limits with their own warning codes, which are
// ignored by default like the pre-Amsterdam ones.
#[forgetest]
fn build_ignores_amsterdam_code_size_warnings(prj: _, cmd: _) {
    prj.add_source(
        "LargeRuntime.sol",
        &format!("pragma solidity =0.8.39;\n{}", generate_large_runtime_contract(140_000)),
    );
    prj.update_config(|config| {
        config.solc = Some(foundry_config::SolcReq::Version(semver::Version::new(0, 8, 39)));
        config.evm_version = EvmVersion::Amsterdam;
        config.experimental = true;
    });

    cmd.arg("build").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);

    prj.update_config(|config| {
        config.ignored_error_codes = vec![SolidityErrorCode::SpdxLicenseNotProvided];
    });
    cmd.forge_fuse().args(["build", "--force"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (5776): Contract code size is 140343 bytes and exceeds 65536 bytes (a limit introduced in Amsterdam). This contract may not be deployable on Mainnet. Consider enabling the optimizer (with a low "runs" value!), turning off revert strings, or using libraries.
 [FILE]:3:1:
  |
3 | contract LargeRuntime {
  | ^ (Relevant source part starts here and spans across multiple lines).

Warning (7868): Contract initcode size is 140373 bytes and exceeds 131072 bytes (a limit introduced in Amsterdam). This contract may not be deployable on Mainnet. Consider enabling the optimizer (with a low "runs" value!), turning off revert strings, or using libraries.
 [FILE]:3:1:
  |
3 | contract LargeRuntime {
  | ^ (Relevant source part starts here and spans across multiple lines).


"#]]);
}

// tests build output is as expected
#[forgetest_init]
fn exact_build_output(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args(["build", "--force"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);
}

#[forgetest_init]
fn verbose_build_displays_compiler_profiles_in_combined_output(prj: _, cmd: _) {
    prj.add_source("Default.sol", "contract Default {}");
    prj.add_source("NoMetadata.sol", "contract NoMetadata {}");
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.optimizer_runs = Some(777);
        config.via_ir = true;
        config.evm_version = EvmVersion::Cancun;
        config.additional_compiler_profiles = vec![SettingsOverrides {
            name: "no-metadata".to_string(),
            via_ir: None,
            evm_version: None,
            optimizer: None,
            optimizer_runs: None,
            bytecode_hash: Some(BytecodeHash::None),
        }];
        config.compilation_restrictions = vec![CompilationRestrictions {
            paths: "src/NoMetadata.sol".parse().unwrap(),
            version: None,
            compiler: None,
            via_ir: None,
            bytecode_hash: Some(BytecodeHash::None),
            min_optimizer_runs: None,
            optimizer_runs: None,
            max_optimizer_runs: None,
            min_evm_version: None,
            evm_version: None,
            max_evm_version: None,
        }];
    });

    let combined_path = prj.root().join("combined-build-output.log");
    let stdout = fs::File::create(&combined_path).unwrap();
    let stderr = stdout.try_clone().unwrap();
    let status = cmd
        .cmd()
        .args(["build", "--force", "--no-lint", "-vv"])
        .stdout(stdout)
        .stderr(stderr)
        .status()
        .unwrap();
    let output = fs::read_to_string(combined_path).unwrap();
    assert!(status.success(), "{output}");
    let mut settings = output
        .lines()
        .filter(|line| line.starts_with("Compiler settings for "))
        .map(|line| {
            let (_, settings) = line.split_once(" (profile: ").unwrap();
            format!("Compiler settings (profile: {settings}")
        })
        .collect::<Vec<_>>();
    settings.sort_unstable();
    assert_data_eq!(
        settings.join("\n").into_data(),
        str![[r#"
Compiler settings (profile: default): optimizer=true, optimizer_runs=777, via_ir=true, evm_version=cancun
Compiler settings (profile: no-metadata): optimizer=true, optimizer_runs=777, via_ir=true, evm_version=cancun
"#]],
    );
}

// tests build output is as expected
#[forgetest_init]
fn build_sizes_no_forge_std(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.solc = Some(foundry_config::SolcReq::Version(semver::Version::new(0, 8, 26)));
    });

    cmd.args(["build", "--sizes"]).assert_success().stdout_eq(str![[r#"
...

╭----------+------------------+-------------------+--------------------+---------------------╮
| Contract | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
+============================================================================================+
| Counter  | 481              | 509               | 24,095             | 48,643              |
╰----------+------------------+-------------------+--------------------+---------------------╯


"#]]);

    cmd.forge_fuse().args(["build", "--sizes", "--json"]).assert_success().stdout_eq(
        str![[r#"
{
  "Counter": {
    "runtime_size": 481,
    "init_size": 509,
    "runtime_margin": 24095,
    "init_margin": 48643
  }
}
"#]]
        .is_json(),
    );

    cmd.forge_fuse().args(["build", "--sizes", "--md"]).assert_success().stdout_eq(str![[r#"
...

| Contract | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
|----------|------------------|-------------------|--------------------|---------------------|
| Counter  | 481              | 509               | 24,095             | 48,643              |


"#]]);
}

// tests build output --sizes handles multiple contracts with the same name
#[forgetest_init]
fn build_sizes_multiple_contracts(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_source(
        "Foo",
        r"
contract Foo {
}
",
    );

    prj.add_source(
        "a/Counter",
        r"
contract Counter {
    uint256 public count;
    function increment() public {
        count++;
    }
}
",
    );

    prj.add_source(
        "b/Counter",
        r"
contract Counter {
    uint256 public count;
    function decrement() public {
        count--;
    }
}
",
    );

    cmd.args(["build", "--sizes"]).assert_success().stdout_eq(str![[r#"
...

╭-----------------------------+------------------+-------------------+--------------------+---------------------╮
| Contract                    | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
+===============================================================================================================+
| Counter (src/Counter.sol)   | 481              | 509               | 24,095             | 48,643              |
|-----------------------------+------------------+-------------------+--------------------+---------------------|
| Counter (src/a/Counter.sol) | 344              | 372               | 24,232             | 48,780              |
|-----------------------------+------------------+-------------------+--------------------+---------------------|
| Counter (src/b/Counter.sol) | 291              | 319               | 24,285             | 48,833              |
|-----------------------------+------------------+-------------------+--------------------+---------------------|
| Foo                         | 62               | 88                | 24,514             | 49,064              |
╰-----------------------------+------------------+-------------------+--------------------+---------------------╯


"#]]);

    cmd.forge_fuse().args(["build", "--sizes", "--md"]).assert_success().stdout_eq(str![[r#"
...

| Contract                    | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
|-----------------------------|------------------|-------------------|--------------------|---------------------|
| Counter (src/Counter.sol)   | 481              | 509               | 24,095             | 48,643              |
| Counter (src/a/Counter.sol) | 344              | 372               | 24,232             | 48,780              |
| Counter (src/b/Counter.sol) | 291              | 319               | 24,285             | 48,833              |
| Foo                         | 62               | 88                | 24,514             | 49,064              |


"#]]);
}

// tests build output --sizes --json handles multiple contracts with the same name
#[forgetest_init]
fn build_sizes_multiple_contracts_json(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_source(
        "Foo",
        r"
contract Foo {
}
",
    );

    prj.add_source(
        "a/Counter",
        r"
contract Counter {
    uint256 public count;
    function increment() public {
        count++;
    }
}
",
    );

    prj.add_source(
        "b/Counter",
        r"
contract Counter {
    uint256 public count;
    function decrement() public {
        count--;
    }
}
",
    );

    cmd.args(["build", "--sizes", "--json"]).assert_success().stdout_eq(
        str![[r#"
{
   "Counter (src/Counter.sol)":{
      "runtime_size":481,
      "init_size":509,
      "runtime_margin":24095,
      "init_margin":48643
   },
   "Counter (src/a/Counter.sol)":{
      "runtime_size":344,
      "init_size":372,
      "runtime_margin":24232,
      "init_margin":48780
   },
   "Counter (src/b/Counter.sol)":{
      "runtime_size":291,
      "init_size":319,
      "runtime_margin":24285,
      "init_margin":48833
   },
   "Foo":{
      "runtime_size":62,
      "init_size":88,
      "runtime_margin":24514,
      "init_margin":49064
   }
}
"#]]
        .is_json(),
    );
}

// tests that `--sizes` filters out internal libraries (libraries without any external/public
// functions), which are never deployed on their own.
// <https://github.com/foundry-rs/foundry/issues/1356>
#[forgetest]
fn build_sizes_filters_internal_libraries(prj: _, cmd: _) {
    prj.add_source(
        "Libraries",
        r"
// Internal library: all functions internal, never deployed on its own.
library InternalLib {
    function add(uint256 a, uint256 b) internal pure returns (uint256) {
        return a + b;
    }
}

// Internal library that declares an event and error but no external functions.
library EventLib {
    event Ping(uint256 x);
    error Boom();
    function ping(uint256 a) internal pure returns (uint256) {
        return a;
    }
}

// Public library: deployed and linked.
library PublicLib {
    function sub(uint256 a, uint256 b) public pure returns (uint256) {
        return a - b;
    }
}

contract Consumer {
    using InternalLib for uint256;
    function run(uint256 x) external pure returns (uint256) {
        return x.add(1);
    }
}
",
    );

    // `InternalLib` and `EventLib` must not appear; `PublicLib` and `Consumer` must.
    cmd.args(["build", "--sizes"]).assert_success().stdout_eq(str![[r#"
...

╭-----------+------------------+-------------------+--------------------+---------------------╮
| Contract  | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
+=============================================================================================+
| Consumer  | 430              | 458               | 24,146             | 48,694              |
|-----------+------------------+-------------------+--------------------+---------------------|
| PublicLib | 432              | 509               | 24,144             | 48,643              |
╰-----------+------------------+-------------------+--------------------+---------------------╯


"#]]);

    cmd.forge_fuse().args(["build", "--sizes", "--json"]).assert_success().stdout_eq(
        str![[r#"
{
  "Consumer": {
    "runtime_size": 430,
    "init_size": 458,
    "runtime_margin": 24146,
    "init_margin": 48694
  },
  "PublicLib": {
    "runtime_size": 432,
    "init_size": 509,
    "runtime_margin": 24144,
    "init_margin": 48643
  }
}
"#]]
        .is_json(),
    );
}

// tests that when a filtered internal library shares a name with a kept contract, the survivor is
// unique and prints without the `(path)` disambiguation suffix.
// <https://github.com/foundry-rs/foundry/issues/1356>
#[forgetest]
fn build_sizes_filtered_internal_library_frees_unique_name(prj: _, cmd: _) {
    prj.add_source(
        "a/Foo",
        r"
library Foo {
    function add(uint256 a) internal pure returns (uint256) {
        return a + 1;
    }
}
",
    );
    prj.add_source(
        "b/Foo",
        r"
contract Foo {
    function f() external pure returns (uint256) {
        return 1;
    }
}
",
    );

    cmd.args(["build", "--sizes"]).assert_success().stdout_eq(str![[r#"
...

╭----------+------------------+-------------------+--------------------+---------------------╮
| Contract | Runtime Size (B) | Initcode Size (B) | Runtime Margin (B) | Initcode Margin (B) |
+============================================================================================+
| Foo      | 175              | 201               | 24,401             | 48,951              |
╰----------+------------------+-------------------+--------------------+---------------------╯


"#]]);
}

// tests that skip key in config can be used to skip non-compilable contract
#[forgetest_init]
fn test_can_skip_contract(prj: _, cmd: _) {
    prj.add_source(
        "InvalidContract",
        r"
contract InvalidContract {
    some_invalid_syntax
}
",
    );

    prj.add_source(
        "ValidContract",
        r"
contract ValidContract {}
",
    );

    prj.update_config(|config| {
        config.skip = vec![Glob::new("src/InvalidContract.sol").unwrap().into()];
    });

    cmd.args(["build"]).assert_success();
}

// <https://github.com/foundry-rs/foundry/issues/11149>
#[forgetest_init]
fn test_consistent_build_output(prj: _, cmd: _) {
    prj.add_source(
        "AContract.sol",
        r#"
import {B} from "/badpath/B.sol";

contract A is B {}
   "#,
    );

    prj.add_source(
        "CContract.sol",
        r#"
import {B} from "badpath/B.sol";

contract C is B {}
   "#,
    );

    cmd.args(["build", "src/AContract.sol"]).assert_failure().stdout_eq(str![[r#"
...
Unable to resolve imports:
      "/badpath/B.sol" in "[..]"
with remappings:
      forge-std/=[..]
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]

"#]]);
    cmd.forge_fuse().args(["build", "src/CContract.sol"]).assert_failure().stdout_eq(str![[r#"
Unable to resolve imports:
      "badpath/B.sol" in "[..]"
with remappings:
      forge-std/=[..]
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/12458>
// <https://github.com/foundry-rs/foundry/issues/12496>
#[forgetest]
fn build_with_invalid_natspec(prj: _, cmd: _) {
    prj.add_source(
        "ContractWithInvalidNatspec.sol",
        r#"
contract ContractA {
    /// @deprecated quoteExactOutputSingle and exactOutput. Use QuoterV2 instead.
}

/// Some editors highlight `@note` or `@todo`
/// @note foo bar

/// @title ContractB
contract ContractB {
    /**
    some example code in a comment:
    import { Ownable } from "@openzeppelin/contracts/access/Ownable.sol";
    */
}
   "#,
    );

    cmd.args(["build", "src/ContractWithInvalidNatspec.sol"]).assert_success().stderr_eq(str![[
        r#"
warning[6546]: invalid natspec tag '@deprecated', custom tags must use format '@custom:name'
  [FILE]:5:5
  │
5 │     /// @deprecated quoteExactOutputSingle and exactOutput. Use QuoterV2 instead.
  │     ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
  │
...

warning[6546]: invalid natspec tag '@note', custom tags must use format '@custom:name'
  [FILE]:9:1
  │
9 │ /// @note foo bar
  │ ━━━━━━━━━━━━━━━━━
  │
...

"#
    ]]);
}

// tests that build succeeds without warning when no soldeer.lock exists
#[forgetest_init]
fn build_no_warning_without_soldeer_lock(prj: _, cmd: _) {
    let soldeer_lock = prj.root().join("soldeer.lock");
    // soldeer.lock should not exist in a fresh project
    assert!(!soldeer_lock.exists());

    cmd.args(["build"]).assert_success().stderr_eq(str![[r#"
"#]]);
}

// tests that build names the missing Soldeer dependencies and the command that installs them
#[forgetest_init]
fn build_warns_about_missing_soldeer_dependencies(prj: _, cmd: _) {
    fs::write(
        prj.root().join("soldeer.lock"),
        r#"[[dependencies]]
name = "dep-a"
version = "1.0.0"
url = "https://example.com/dep-a.zip"
checksum = "00"
integrity = "00"

[[dependencies]]
name = "dep-b"
version = "2.1.0"
url = "https://example.com/dep-b.zip"
checksum = "00"
integrity = "00"
"#,
    )
    .unwrap();

    // `dep-b` is installed, but its content does not match the integrity hash.
    let dep_b = prj.root().join("dependencies").join("dep-b-2.1.0");
    fs::create_dir_all(&dep_b).unwrap();
    fs::write(dep_b.join("B.sol"), "contract B {}").unwrap();

    cmd.args(["build"]).assert_success().stderr_eq(str![[r#"
Warning: Soldeer dependencies listed in `soldeer.lock` are not installed: dep-a~1.0.0. Run `forge soldeer install` to install them.
Warning: Soldeer dependencies do not match `soldeer.lock`: dep-b~2.1.0. Save any local changes before running `forge soldeer install` to reinstall them.

"#]]);
}

#[forgetest_init]
fn build_locked_succeeds_when_dependencies_match(cmd: _) {
    cmd.args(["build", "--locked"]).assert_success();
}

#[forgetest]
fn build_locked_succeeds_without_lockfile_or_dependencies(prj: _, cmd: _) {
    assert!(!prj.root().join("foundry.lock").exists());

    cmd.args(["build"]).assert_success().stderr_eq("");
    cmd.forge_fuse().args(["build", "--locked"]).assert_success().stderr_eq("");
}

#[forgetest]
fn build_locked_rejects_lockfile_outside_git_repository(prj: _, cmd: _) {
    fs::write(prj.root().join("foundry.lock"), "{}").unwrap();

    let output = cmd.args(["build", "--locked"]).assert_failure();
    assert!(
        output.get_output().stderr_lossy().contains("not a git repository"),
        "{}",
        output.get_output().stderr_lossy()
    );
}

#[forgetest]
fn build_locked_honors_git_environment(prj: _, cmd: _) {
    let project = prj.root().join("nested");
    fs::create_dir(&project).unwrap();
    let repository = prj.root().join("repository");
    fs::create_dir(&repository).unwrap();
    git(&repository, &["init"]);
    git(&repository, &["config", "user.email", "foundry@example.com"]);
    git(&repository, &["config", "user.name", "Foundry"]);
    git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
    let head = git(&repository, &["rev-parse", "HEAD"]);

    fs::write(
        prj.root().join(".gitmodules"),
        "[submodule \"nested/lib/dep\"]\n\tpath = nested/lib/dep\n\turl = ../dep\n",
    )
    .unwrap();
    let git_dir = Path::new("../repository/.git");
    let output = Command::new("git")
        .current_dir(&project)
        .env("GIT_DIR", git_dir)
        .env("GIT_WORK_TREE", "..")
        .args(["update-index", "--add", "--cacheinfo", "160000", &head, "nested/lib/dep"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    cmd.env("GIT_DIR", git_dir);
    cmd.env("GIT_WORK_TREE", "..");
    cmd.args(["build", "--locked", "--root", "nested"]).assert_failure().stderr_eq(str![[r#"
Error: foundry.lock does not match installed dependencies:
  lib/dep: missing from foundry.lock
  lib/dep: dependency submodule is not initialized

"#]]);
}

#[forgetest]
fn locked_is_build_only(cmd: _) {
    let output = cmd.args(["config", "--locked"]).assert_failure();
    assert!(
        output.get_output().stderr_lossy().contains("unexpected argument '--locked'"),
        "{}",
        output.get_output().stderr_lossy()
    );
}

#[forgetest_init]
fn build_locked_rejects_malformed_lockfile(prj: _, cmd: _) {
    fs::write(prj.root().join("foundry.lock"), "not json").unwrap();

    cmd.args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: Failed to read foundry.lock

Context:
- expected ident at line 1 column 2

"#]]);
}

#[forgetest_init]
fn build_checks_foundry_lock_only_when_locked(prj: _, cmd: _) {
    let foundry_lock = prj.root().join("foundry.lock");
    let lockfile = r#"{
  "lib/forge-std": {
    "rev": "0000000000000000000000000000000000000000"
  }
}"#;
    fs::write(&foundry_lock, lockfile).unwrap();

    cmd.args(["build"]).assert_success().stderr_eq("");

    fs::write(prj.root().join("src/Broken.sol"), "this is not Solidity").unwrap();

    cmd.forge_fuse().args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[
        r#"
Error: foundry.lock does not match installed dependencies:
  lib/forge-std: expected 0000000000000000000000000000000000000000, found [..]

"#
    ]]);
    assert_eq!(fs::read_to_string(foundry_lock).unwrap(), lockfile);
}

#[forgetest_init]
fn build_locked_reports_uninitialized_dependency_without_installing(prj: _, cmd: _) {
    let root = prj.root();
    let foundry_lock = fs::read(root.join("foundry.lock")).unwrap();
    let status = std::process::Command::new("git")
        .current_dir(root)
        .args(["submodule", "deinit", "-f", "lib/forge-std"])
        .status()
        .unwrap();
    assert!(status.success());
    let index = fs::read(root.join(".git/index")).unwrap();
    let git_config = fs::read(root.join(".git/config")).unwrap();

    cmd.args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: foundry.lock does not match installed dependencies:
  lib/forge-std: dependency submodule is not initialized (expected [..])

"#]]);
    assert_eq!(fs::read(root.join("foundry.lock")).unwrap(), foundry_lock);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(root.join(".git/config")).unwrap(), git_config);
    assert!(!root.join("lib/forge-std/.git").exists());
}

#[forgetest_init]
fn build_locked_preserves_uninitialized_state_without_lock_entry(prj: _, cmd: _) {
    let root = prj.root();
    fs::remove_file(root.join("foundry.lock")).unwrap();
    let status = std::process::Command::new("git")
        .current_dir(root)
        .args(["submodule", "deinit", "-f", "lib/forge-std"])
        .status()
        .unwrap();
    assert!(status.success());

    cmd.args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: foundry.lock does not match installed dependencies:
  lib/forge-std: missing from foundry.lock
  lib/forge-std: dependency submodule is not initialized

"#]]);
    assert!(!root.join("foundry.lock").exists());
    assert!(!root.join("lib/forge-std/.git").exists());
}

#[forgetest_init]
fn build_locked_preserves_conflict_without_lock_entry(prj: _, cmd: _) {
    let root = prj.root();
    let submodule = root.join("lib/forge-std");
    let rev = |args: &[&str]| {
        let output = Command::new("git").current_dir(&submodule).args(args).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    let current = rev(&["rev-parse", "HEAD"]);
    let previous = rev(&["rev-parse", "HEAD^"]);
    fs::remove_file(root.join("foundry.lock")).unwrap();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["update-index", "--force-remove", "lib/forge-std"])
            .status()
            .unwrap()
            .success()
    );
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        child.stdin.take().unwrap(),
        "160000 {previous} 1\tlib/forge-std\n160000 {current} 2\tlib/forge-std\n160000 {previous} 3\tlib/forge-std\n"
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
    let index = fs::read(root.join(".git/index")).unwrap();

    cmd.args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: foundry.lock does not match installed dependencies:
  lib/forge-std: missing from foundry.lock
  lib/forge-std: dependency submodule has merge conflicts

"#]]);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
}

#[forgetest_init]
fn build_locked_reports_stale_lockfile_entries(prj: _, cmd: _) {
    let foundry_lock = prj.root().join("foundry.lock");
    let mut lockfile: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&foundry_lock).unwrap()).unwrap();
    lockfile["lib/stale"] = serde_json::json!({
        "rev": "0000000000000000000000000000000000000000"
    });
    fs::write(foundry_lock, serde_json::to_vec_pretty(&lockfile).unwrap()).unwrap();

    cmd.args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: foundry.lock does not match installed dependencies:
  lib/stale: dependency submodule is missing (expected 0000000000000000000000000000000000000000)

"#]]);
}

#[forgetest]
fn build_locked_supports_projects_nested_in_parent_repository(prj: _, cmd: _) {
    cmd.git_init();
    cmd.args(["init", "nested", "--use-parent-git"]).assert_success();

    let root = prj.root();
    let output = Command::new("git")
        .current_dir(root)
        .args(["-c", "protocol.file.allow=always", "submodule", "add", "--"])
        .arg(root.join("nested/lib/forge-std"))
        .arg("sibling")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    cmd.forge_fuse().args(["install", "--root", "nested"]).assert_success();
    let foundry_lock = root.join("nested/foundry.lock");
    let mut lockfile: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&foundry_lock).unwrap()).unwrap();
    assert!(lockfile.get("../sibling").is_some());
    for (path, dependency) in lockfile.as_object_mut().unwrap() {
        dependency["rev"] =
            serde_json::Value::String(git(&root.join("nested").join(path), &["rev-parse", "HEAD"]));
    }
    fs::write(foundry_lock, serde_json::to_vec_pretty(&lockfile).unwrap()).unwrap();

    cmd.forge_fuse().args(["build", "--locked", "--no-lint", "--root", "nested"]).assert_success();
}

#[forgetest_init]
fn build_locked_supports_dependency_paths_with_spaces(prj: _, cmd: _) {
    let root = prj.root();
    git(root, &["mv", "lib/forge-std", "lib/forge std"]);

    let foundry_lock = root.join("foundry.lock");
    let mut lockfile: BTreeMap<PathBuf, serde_json::Value> =
        serde_json::from_str(&fs::read_to_string(&foundry_lock).unwrap()).unwrap();
    let forge_std = lockfile.remove(Path::new("lib/forge-std")).unwrap();
    lockfile.insert("lib/forge std".into(), forge_std);
    fs::write(foundry_lock, serde_json::to_vec_pretty(&lockfile).unwrap()).unwrap();

    cmd.args(["build", "--locked"]).assert_success();
}

#[forgetest_init]
fn build_locked_accepts_modified_submodule_when_head_matches_lock(prj: _, cmd: _) {
    let root = prj.root();
    let submodule = root.join("lib/forge-std");
    let previous = git(&submodule, &["rev-parse", "HEAD^"]);
    git(root, &["update-index", "--cacheinfo", "160000", &previous, "lib/forge-std"]);

    cmd.args(["build", "--locked"]).assert_success();
}

#[forgetest_init]
fn build_locked_reports_all_mismatches_in_path_order(prj: _, cmd: _) {
    let root = prj.root();
    add_local_submodule(root, "lib/second");
    let foundry_lock = root.join("foundry.lock");
    let mut lockfile: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&foundry_lock).unwrap()).unwrap();
    lockfile["lib/forge-std"]["rev"] =
        serde_json::Value::String("0000000000000000000000000000000000000000".to_string());
    lockfile["lib/stale"] = serde_json::json!({
        "rev": "1111111111111111111111111111111111111111"
    });
    fs::write(foundry_lock, serde_json::to_vec_pretty(&lockfile).unwrap()).unwrap();

    cmd.args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: foundry.lock does not match installed dependencies:
  lib/forge-std: expected 0000000000000000000000000000000000000000, found [..]
  lib/second: missing from foundry.lock (found [..])
  lib/stale: dependency submodule is missing (expected 1111111111111111111111111111111111111111)

"#]]);
}

#[forgetest_init]
fn build_locked_supports_custom_dependency_directory(prj: _, cmd: _) {
    let root = prj.root();
    fs::create_dir(root.join("dependencies")).unwrap();
    git(root, &["mv", "lib/forge-std", "dependencies/forge-std"]);
    prj.update_config(|config| config.libs = vec!["dependencies".into()]);

    let foundry_lock = root.join("foundry.lock");
    let mut lockfile: BTreeMap<PathBuf, serde_json::Value> =
        serde_json::from_str(&fs::read_to_string(&foundry_lock).unwrap()).unwrap();
    let forge_std = lockfile.remove(Path::new("lib/forge-std")).unwrap();
    lockfile.insert("dependencies/forge-std".into(), forge_std);
    fs::write(foundry_lock, serde_json::to_vec_pretty(&lockfile).unwrap()).unwrap();

    cmd.args(["build", "--locked"]).assert_success();
}

#[forgetest_init]
fn build_locked_supports_project_root_as_dependency_directory(prj: _, cmd: _) {
    prj.update_config(|config| config.libs = vec![".".into()]);

    cmd.args(["build", "--locked"]).assert_success();
}

#[forgetest_init]
fn build_locked_matches_submodules_outside_dependency_directory(prj: _, cmd: _) {
    let root = prj.root();
    add_local_submodule(root, "vendor/second");

    cmd.forge_fuse().args(["install"]).assert_success();

    let mut lockfile: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("foundry.lock")).unwrap()).unwrap();
    assert!(lockfile.get("vendor/second").is_some());
    lockfile["lib/forge-std"]["rev"] =
        serde_json::Value::String(git(&root.join("lib/forge-std"), &["rev-parse", "HEAD"]));
    fs::write(root.join("foundry.lock"), serde_json::to_vec_pretty(&lockfile).unwrap()).unwrap();

    cmd.forge_fuse().args(["build", "--locked"]).assert_success();
}

#[forgetest_init]
fn build_locked_aggregates_missing_submodule_mapping(prj: _, cmd: _) {
    let root = prj.root();
    let head = git(&root.join("lib/forge-std"), &["rev-parse", "HEAD"]);
    git(root, &["update-index", "--add", "--cacheinfo", "160000", &head, "lib/unmapped"]);
    let mut gitmodules = fs::read_to_string(root.join(".gitmodules")).unwrap();
    gitmodules.push_str("\n[submodule \"lib/unmapped\"]\n\turl = ../unmapped\n");
    fs::write(root.join(".gitmodules"), gitmodules).unwrap();

    let foundry_lock = root.join("foundry.lock");
    let mut lockfile: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&foundry_lock).unwrap()).unwrap();
    lockfile["lib/stale"] = serde_json::json!({
        "rev": "1111111111111111111111111111111111111111"
    });
    fs::write(foundry_lock, serde_json::to_vec_pretty(&lockfile).unwrap()).unwrap();

    cmd.args(["build", "--locked"]).assert_failure().stdout_eq("").stderr_eq(str![[r#"
Error: foundry.lock does not match installed dependencies:
  lib/stale: dependency submodule is missing (expected 1111111111111111111111111111111111111111)
  lib/unmapped: dependency submodule is missing from .gitmodules

"#]]);
}

#[forgetest]
fn deny_warnings_checks_warm_cache(prj: _, cmd: _) {
    prj.add_source(
        "Warn.sol",
        r#"// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;
contract Warn {
    function f(uint256 a) public pure returns (uint256) {
        uint256 unused;
        return a;
    }
}
"#,
    );
    cmd.forge_fuse().arg("build").assert_success();
    cmd.forge_fuse().args(["build", "--deny", "warnings"]).assert_failure();
    cmd.forge_fuse().args(["test", "--deny", "warnings"]).assert_failure();
    prj.update_config(|config| config.deny = foundry_config::DenyLevel::Warnings);
    cmd.forge_fuse().arg("build").assert_failure();
}

fn add_linked_library_sources(prj: &TestProject) {
    prj.add_source(
        "Lib.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
library Lib {
    function foo() public pure returns (uint256) { return 42; }
}
"#,
    );
    prj.add_source(
        "Consumer.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import {Lib} from "./Lib.sol";
contract Consumer {
    function value() public pure returns (uint256) { return Lib.foo(); }
}
"#,
    );
}

#[forgetest]
fn disallow_linked_libraries_prelinked_cache(prj: _, cmd: _) {
    add_linked_library_sources(&prj);
    prj.update_config(|config| {
        config.libraries =
            vec!["src/Lib.sol:Lib:0x0000000000000000000000000000000000000001".to_string()];
    });
    cmd.forge_fuse().arg("build").assert_success();
    prj.update_config(|config| config.allow_linked_libraries = false);
    for args in [vec!["build"], vec!["build"], vec!["build", "--force"]] {
        cmd.forge_fuse().args(args).assert_failure().stderr_eq(str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]]);
    }
    prj.update_config(|config| config.allow_linked_libraries = true);
    cmd.forge_fuse().arg("build").assert_success();
}

#[forgetest]
fn disallow_linked_libraries_cached_unlinked(prj: _, cmd: _) {
    add_linked_library_sources(&prj);
    cmd.forge_fuse().arg("build").assert_success();
    for _ in 0..2 {
        cmd.forge_fuse().args(["build", "--disallow-linked-libraries"]).assert_failure().stderr_eq(
            str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]],
        );
    }
}

#[forgetest]
fn disallow_linked_libraries_cli_precedence(prj: _, cmd: _) {
    add_linked_library_sources(&prj);
    fs::write(
        prj.root().join("foundry.toml"),
        r#"
[profile.default]
allow_linked_libraries = true
[profile.ci]
allow_linked_libraries = true
"#,
    )
    .unwrap();
    for profile in ["default", "ci"] {
        cmd.forge_fuse().args(["build", "--disallow-linked-libraries"]);
        cmd.env("FOUNDRY_ALLOW_LINKED_LIBRARIES", "true");
        cmd.env("FOUNDRY_PROFILE", profile);
        cmd.assert_failure().stderr_eq(str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]]);
    }
}

#[forgetest]
fn disallow_linked_libraries_execution_commands(prj: _, cmd: _) {
    add_linked_library_sources(&prj);
    prj.add_test(
        "Linked.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import {Lib} from "../src/Lib.sol";
contract LinkedTest {
    function testLinked() public pure { require(Lib.foo() == 42); }
}
"#,
    );
    prj.add_script(
        "Linked.s.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import {Lib} from "../src/Lib.sol";
contract LinkedScript {
    function run() public pure { require(Lib.foo() == 42); }
}
"#,
    );
    let cases = [
        (
            vec!["test", "--match-test", "testLinked"],
            str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
  test/Linked.t.sol:LinkedTest links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]],
        ),
        (
            vec!["script", "script/Linked.s.sol:LinkedScript"],
            str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  script/Linked.s.sol:LinkedScript links src/Lib.sol:Lib
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]],
        ),
        (
            vec!["create", "src/Consumer.sol:Consumer", "--chain", "1"],
            str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]],
        ),
        (
            vec!["coverage", "--quiet"],
            str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  script/Linked.s.sol:LinkedScript links src/Lib.sol:Lib
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
  test/Linked.t.sol:LinkedTest links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]],
        ),
    ];
    for dynamic_test_linking in [false, true] {
        prj.update_config(|config| config.dynamic_test_linking = dynamic_test_linking);
        for (args, expected) in &cases {
            cmd.forge_fuse()
                .args(args)
                .arg("--disallow-linked-libraries")
                .assert_failure()
                .stderr_eq(expected.clone());
            prj.update_config(|config| config.allow_linked_libraries = false);
            cmd.forge_fuse().args(args).assert_failure().stderr_eq(expected.clone());
            prj.update_config(|config| config.allow_linked_libraries = true);
        }
    }
}

#[forgetest]
fn disallow_linked_libraries_json(prj: _, cmd: _) {
    add_linked_library_sources(&prj);
    for args in [
        vec!["build", "--json", "--force"],
        vec!["build", "--json"],
        vec!["build", "--json", "--sizes"],
        vec!["build", "--json", "--names"],
    ] {
        cmd.forge_fuse().args(args).arg("--disallow-linked-libraries")
            .assert_failure().stderr_eq("").stdout_eq(str![[r#"
{
  "errors": [
    {
      "type": "LinkedLibraryError",
      "component": "foundry",
      "severity": "error",
      "errorCode": null,
      "message": "Linked libraries are not allowed (`allow_linked_libraries = false`):\n  src/Consumer.sol:Consumer links src/Lib.sol:Lib\nhelp: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`",
      "formattedMessage": null
    }
  ],
  "sources": "{...}",
  "contracts": "{...}",
  "build_infos": "{...}"
}
"#]].is_json());
    }
}

#[forgetest]
fn disallow_linked_libraries_dynamic_test_linking(prj: _, cmd: _) {
    prj.add_source(
        "Target.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
library InternalLib {
    function identity(uint256 n) internal pure returns (uint256) { return n; }
}
library UnusedLib {
    function unused() public pure returns (uint256) { return 7; }
}
contract Target {
    uint256 public value;
    constructor(uint256 n) { value = InternalLib.identity(n); }
}
"#,
    );
    prj.add_test(
        "Deploy.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import {Target} from "../src/Target.sol";
contract DeployTest {
    function testDeploy() public { require(new Target(42).value() == 42); }
}
"#,
    );
    prj.add_script(
        "Deploy.s.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import {Target} from "../src/Target.sol";
contract DeployScript {
    function run() public { require(new Target(42).value() == 42); }
}
"#,
    );
    for dynamic_test_linking in [false, true] {
        prj.update_config(|config| {
            config.allow_linked_libraries = false;
            config.dynamic_test_linking = dynamic_test_linking;
            // An unused address entry must not reject contracts without library dependencies.
            config.libraries = vec![
                "src/Target.sol:InternalLib:0x0000000000000000000000000000000000000001".to_string(),
            ];
        });
        for _ in 0..2 {
            cmd.forge_fuse().arg("build").assert_success();
            cmd.forge_fuse()
                .args(["test", "--match-test", "testDeploy"])
                .assert_success()
                .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/Deploy.t.sol:DeployTest
[PASS] testDeploy() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
            cmd.forge_fuse().args(["script", "script/Deploy.s.sol:DeployScript"]).assert_success();
        }
    }
    // Confirm the prohibition did not silently disable the dynamic deployment rewrite.
    cmd.forge_fuse().args(["test", "--match-test", "testDeploy", "-vvvv"])
        .assert_success().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/Deploy.t.sol:DeployTest
[PASS] testDeploy() ([GAS])
Traces:
  [[..]] DeployTest::testDeploy()
    ├─ [[..]] VM::deployCode("src/Target.sol:Target", 0x000000000000000000000000000000000000000000000000000000000000002a)
    │   ├─ [[..]] → new Target@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   │   └─ ← [Return] [..] bytes of code
    │   └─ ← [Return] Target: [0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f]
    ├─ [[..]] Target::value() [staticcall]
    │   └─ ← [Return] 42
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
    cmd.forge_fuse().args(["coverage", "--quiet"]).assert_success();
}

#[forgetest]
fn disallow_linked_libraries_dynamic_dependency(prj: _, cmd: _) {
    add_linked_library_sources(&prj);
    prj.add_test(
        "Deploy.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import {Consumer} from "../src/Consumer.sol";
contract DeployTest {
    function testDeploy() public { require(new Consumer().value() == 42); }
}
"#,
    );
    for dynamic_test_linking in [false, true] {
        prj.update_config(|config| {
            config.allow_linked_libraries = false;
            config.dynamic_test_linking = dynamic_test_linking;
        });
        let expected = if dynamic_test_linking {
            str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]]
        } else {
            str![[r#"
Error: Linked libraries are not allowed (`allow_linked_libraries = false`):
  src/Consumer.sol:Consumer links src/Lib.sol:Lib
  test/Deploy.t.sol:DeployTest links src/Lib.sol:Lib
help: make the library functions `internal` to inline them, or set `allow_linked_libraries = true`

"#]]
        };
        cmd.forge_fuse()
            .args(["test", "--match-test", "testDeploy"])
            .assert_failure()
            .stderr_eq(expected);
        // Discovery remains available without enforcing unrelated cached executable artifacts.
        cmd.forge_fuse().args(["test", "--list"]).assert_success();
        cmd.forge_fuse()
            .args(["inspect", "Consumer", "libraries"])
            .assert_success()
            .stdout_eq(str![[r#"
src/Lib.sol:Lib

"#]])
            .stderr_eq(str![[r#"
Dynamically linked libraries:

"#]]);
    }
}

#[forgetest]
fn disallow_linked_libraries_json_compiler_errors(prj: _, cmd: _) {
    add_linked_library_sources(&prj);
    cmd.forge_fuse().arg("build").assert_success();
    prj.add_source(
        "Broken.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
contract Broken {
    function fail() public { missing(); }
}
"#,
    );
    cmd.forge_fuse()
        .args(["build", "--json", "--disallow-linked-libraries"])
        .assert_failure()
        .stderr_eq("")
        .stdout_eq(
            str![[r#"
{
  "errors": [
    {
      "sourceLocation": "{...}",
      "type": "DeclarationError",
      "component": "general",
      "severity": "error",
      "errorCode": "7576",
      "message": "Undeclared identifier.",
      "formattedMessage": "{...}"
    }
  ],
  "sources": "{...}",
  "contracts": "{...}",
  "build_infos": "{...}"
}
"#]]
            .is_json(),
        );
}
