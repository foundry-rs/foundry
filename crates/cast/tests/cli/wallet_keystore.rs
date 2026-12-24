//! CLI tests for wallet keystore commands.

use super::*;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

/// Restores search permission so the temporary project can be torn down, even on panic.
#[cfg(unix)]
struct RestorePermissions<'a>(&'a Path);

#[cfg(unix)]
impl Drop for RestorePermissions<'_> {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
    }
}

#[casttest]
fn browser_wallet_commands_expose_browser_option(cmd: _) {
    for (name, args) in [
        ("call", &["call", "--help"][..]),
        ("estimate", &["estimate", "--help"]),
        ("access-list", &["access-list", "--help"]),
        ("wallet address", &["wallet", "address", "--help"]),
        ("wallet sign", &["wallet", "sign", "--help"]),
    ] {
        let output = cmd.cast_fuse().args(args).assert_success().get_output().stdout_lossy();
        assert!(
            output.contains("--browser"),
            "expected {name} help to expose --browser:\n{output}"
        );
    }
}

// tests that we can create a new wallet
#[casttest]
fn new_wallet(cmd: _) {
    cmd.args(["wallet", "new"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]	0x[..]

"#]])
        .stderr_eq(str![[r#"
Successfully created new keypair.
[ADDRESS]
[PRIVATE_KEY]

"#]]);
}

// tests that we can create a new wallet (verbose variant)
#[casttest]
fn new_wallet_verbose(cmd: _) {
    cmd.args(["wallet", "new", "-v"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]	0x[..]

"#]])
        .stderr_eq(str![[r#"
Successfully created new keypair.
[ADDRESS]
[PUBLIC_KEY]
[PRIVATE_KEY]

"#]]);
}

// tests that the machine-readable stdout record is omitted on an interactive terminal, where it
// would duplicate the stderr prose
#[test]
#[cfg(unix)]
fn new_wallet_tty_omits_stdout_record() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cast"));
    command.env("NO_COLOR", "1").env("TERM", "dumb").args(["wallet", "new"]);

    let mut session = spawn_with_options(
        command,
        Options {
            timeout_ms: Some(30_000),
            strip_ansi_escape_codes: true,
            encoding: Encoding::UTF8,
        },
    )
    .unwrap();

    session.exp_string("Successfully created new keypair.").unwrap();
    session.exp_string("Address:").unwrap();
    session.exp_string("Private key: 0x").unwrap();
    // Only the private key value may follow; the `address\tprivate_key` record must not be
    // printed to a tty.
    let rest = session.exp_eof().unwrap();
    assert!(
        !rest.contains("0x") && !rest.contains('\t'),
        "unexpected stdout record on tty: {rest:?}"
    );
}

// tests that we can create a new wallet with json output
#[casttest]
fn new_wallet_json(cmd: _) {
    cmd.args(["wallet", "new", "--json"]).assert_success().stdout_eq(
        str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [
    {
      "address": "{...}",
      "public_key": "{...}",
      "private_key": "{...}"
    }
  ],
  "errors": [],
  "warnings": []
}

"#]]
        .is_json(),
    );
}

// tests that `--json -v` does not alter stdout (verbosity is stderr-only)
#[casttest]
fn new_wallet_json_verbose(cmd: _) {
    cmd.args(["wallet", "new", "--json", "-v"]).assert_success().stdout_eq(
        str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [
    {
      "address": "{...}",
      "public_key": "{...}",
      "private_key": "{...}"
    }
  ],
  "errors": [],
  "warnings": []
}

"#]]
        .is_json(),
    );
}

// tests that `cast wallet address --json` wraps output in envelope
#[casttest]
fn wallet_address_json(cmd: _) {
    cmd.args([
        "wallet",
        "address",
        "--json",
        "--private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf","errors":[],"warnings":[]}

"#]]);
}

// tests that keystore `--json` output includes address, public_key, path
#[casttest]
fn new_wallet_keystore_json(cmd: _) {
    cmd.args(["wallet", "new", ".", "test-account", "--unsafe-password", "test", "--json"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [
    {
      "address": "{...}",
      "public_key": "{...}",
      "path": "{...}"
    }
  ],
  "errors": [],
  "warnings": []
}

"#]]
            .is_json(),
        );
}

// tests that keystore `--json -v` does not alter stdout (verbosity is stderr-only)
#[casttest]
fn new_wallet_keystore_json_verbose(cmd: _) {
    cmd.args(["wallet", "new", ".", "test-account", "--unsafe-password", "test", "--json", "-v"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [
    {
      "address": "{...}",
      "public_key": "{...}",
      "path": "{...}"
    }
  ],
  "errors": [],
  "warnings": []
}

"#]]
            .is_json(),
        );
}

// tests that we can create a new wallet with keystore
#[casttest]
fn new_wallet_keystore_with_password(cmd: _) {
    cmd.args(["wallet", "new", ".", "test-account", "--unsafe-password", "test"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]

"#]])
        .stderr_eq(str![[r#"
Created new encrypted keystore file: [..]
[ADDRESS]

"#]]);
}

// tests that we can create a new wallet with keystore (verbose variant)
#[casttest]
fn new_wallet_keystore_with_password_verbose(cmd: _) {
    cmd.args(["wallet", "new", ".", "test-account", "--unsafe-password", "test", "-v"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]

"#]])
        .stderr_eq(str![[r#"
Created new encrypted keystore file: [..]
[ADDRESS]
[PUBLIC_KEY]

"#]]);
}

// tests that `cast wallet new` prompts before overwriting an existing keystore file
#[casttest]
fn new_wallet_keystore_overwrite_protection(prj: _, cmd: _) {
    // Create the initial keystore
    cmd.args(["wallet", "new", ".", "test-account", "--unsafe-password", "test"]).assert_success();

    // Attempt to overwrite with stdin "n" — should be cancelled
    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["wallet", "new", ".", "test-account", "--unsafe-password", "test"])
        .stdin("n\n")
        .assert_failure()
        .stdout_eq(str![""])
        .stderr_eq(str![[r#"
The following keystore file(s) already exist:
   - test-account

Do you want to overwrite all 1 file(s)? [y/N]: Error: Operation cancelled. No keystores were modified.

"#]]);
}

// tests that `cast wallet new --force` overwrites existing keystore files without prompting
#[casttest]
fn new_wallet_keystore_overwrite_force(prj: _, cmd: _) {
    // Create the initial keystore
    cmd.args(["wallet", "new", ".", "test-account", "--unsafe-password", "test"]).assert_success();

    // Overwrite with --force — should succeed without prompting
    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["wallet", "new", ".", "test-account", "--unsafe-password", "test", "--force"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]

"#]])
        .stderr_eq(str![[r#"
Created new encrypted keystore file: [..]
[ADDRESS]

"#]]);
}

// tests that `cast wallet new -n 2` prompts before overwriting existing keystore files
#[casttest]
fn new_wallet_keystore_overwrite_protection_multiple(prj: _, cmd: _) {
    // Create 2 keystores: test-account_1 and test-account_2
    cmd.args(["wallet", "new", ".", "test-account", "--unsafe-password", "test", "-n", "2"])
        .assert_success();

    // Attempt to overwrite with stdin "n" — should list both and cancel
    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["wallet", "new", ".", "test-account", "--unsafe-password", "test", "-n", "2"])
        .stdin("n\n")
        .assert_failure()
        .stdout_eq(str![""])
        .stderr_eq(str![[r#"
The following keystore file(s) already exist:
   - test-account_1
   - test-account_2

Do you want to overwrite all 2 file(s)? [y/N]: Error: Operation cancelled. No keystores were modified.

"#]]);
}

// tests that we can create a new wallet with default keystore location
#[casttest]
fn new_wallet_default_keystore(cmd: _) {
    cmd.args(["wallet", "new", "--unsafe-password", "test"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]

"#]])
        .stderr_eq(str![[r#"
Created new encrypted keystore file: [..]
[ADDRESS]

"#]]);

    // Verify the default keystore directory was created
    let keystore_path = dirs::home_dir().unwrap().join(".foundry").join("keystores");
    assert!(keystore_path.exists());
    assert!(keystore_path.is_dir());
}

// tests that `cast wallet new <name>` treats a bare account name like `cast wallet import <name>`
#[casttest]
fn new_wallet_bare_account_name_uses_default_keystore(prj: _, cmd: _) {
    // Windows resolves the home directory through the shell API, ignoring HOME.
    // Use a unique account in the real default keystore directory on every platform.
    let account = prj.root().file_name().unwrap().to_str().unwrap();
    cmd.args(["wallet", "new", account, "--unsafe-password", "test"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]

"#]])
        .stderr_eq(str![[r#"
Created new encrypted keystore file: [..]
[ADDRESS]

"#]]);

    let keystore_path = dirs::home_dir().unwrap().join(".foundry").join("keystores").join(account);
    assert!(keystore_path.is_file(), "expected keystore at {}", keystore_path.display());
    fs::remove_file(keystore_path).unwrap();
}

// tests that a missing path-like argument is still treated as a directory, not an account name
#[casttest]
fn new_wallet_missing_dir_still_errors(cmd: _) {
    cmd.args(["wallet", "new", "./missing-keystore-dir", "--unsafe-password", "test"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: If you specified a directory, please make sure it exists, or create it before running `cast wallet new <DIR>`.
./missing-keystore-dir is not a directory.
Error: [..]

"#]]);
}

// tests that a bare argument whose resolution fails for a reason other than the path being
// missing is reported, rather than silently falling back to the default keystore directory
#[cfg(unix)]
#[casttest]
fn new_wallet_bare_name_unresolvable_symlink_errors(prj: _, cmd: _) {
    let account = "inaccessible-wallet";
    // Resolving a symlink through a directory without search permission fails with
    // `PermissionDenied` instead of `NotFound`.
    let locked = prj.root().join("locked");
    fs::create_dir_all(locked.join("keystores")).unwrap();
    symlink(locked.join("keystores"), prj.root().join(account)).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestorePermissions(&locked);

    cmd.env("HOME", prj.root());
    cmd.args(["wallet", "new", account, "--unsafe-password", "test"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: If you specified a directory, please make sure it exists, or create it before running `cast wallet new <DIR>`.
inaccessible-wallet is not a directory.
Error: [..]

"#]]);

    let keystore_path = prj.root().join(".foundry").join("keystores").join(account);
    assert!(!keystore_path.exists(), "unexpected keystore at {}", keystore_path.display());
}

// tests that a bare account name falls back to the default keystore even when the current
// directory cannot be canonicalized because one of its ancestors is not searchable
#[cfg(unix)]
#[casttest]
fn new_wallet_bare_name_in_unsearchable_cwd_uses_default_keystore(prj: _, cmd: _) {
    let account = "unsearchable-cwd-wallet";
    let locked = prj.root().join("locked");
    let cwd = locked.join("cwd");
    fs::create_dir_all(&cwd).unwrap();
    // Enter the directory before locking its parent; the child inherits it via a relative path.
    cmd.set_current_dir(&cwd);
    cmd.current_dir(".");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestorePermissions(&locked);

    cmd.env("HOME", prj.root());
    cmd.args(["wallet", "new", account, "--unsafe-password", "test"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]

"#]])
        .stderr_eq(str![[r#"
Created new encrypted keystore file: [..]
[ADDRESS]

"#]]);

    let keystore_path = prj.root().join(".foundry").join("keystores").join(account);
    assert!(keystore_path.is_file(), "expected keystore at {}", keystore_path.display());
}

// tests that the two-positional `[PATH] [ACCOUNT_NAME]` form still errors for a missing
// separator-free directory, rather than treating the first argument as an account name
#[casttest]
fn new_wallet_missing_dir_with_account_name_still_errors(cmd: _) {
    cmd.args(["wallet", "new", "missing-dir", "account-name", "--unsafe-password", "test"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: If you specified a directory, please make sure it exists, or create it before running `cast wallet new <DIR>`.
missing-dir is not a directory.
Error: [..]

"#]]);
}

#[casttest]
fn new_wallet_multiple_keys(cmd: _) {
    cmd.args(["wallet", "new", "-n", "2"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]	0x[..]
0x[..]	0x[..]

"#]])
        .stderr_eq(str![[r#"
Successfully created new keypair.
[ADDRESS]
[PRIVATE_KEY]
Successfully created new keypair.
[ADDRESS]
[PRIVATE_KEY]

"#]]);
}

// tests that we can get the address of a keystore file
#[casttest]
fn wallet_address_keystore_with_password_file(cmd: _) {
    let keystore_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/keystore");

    cmd.args([
        "wallet",
        "address",
        "--keystore",
        keystore_dir
            .join("UTC--2022-12-20T10-30-43.591916000Z--ec554aeafe75601aaab43bd4621a22284db566c2")
            .to_str()
            .unwrap(),
        "--password-file",
        keystore_dir.join("password-ec554").to_str().unwrap(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0xeC554aeAFE75601AaAb43Bd4621A22284dB566C2

"#]]);
}

// https://github.com/foundry-rs/foundry/issues/16523
#[test]
#[cfg(unix)]
fn wallet_address_keystore_from_stdin() {
    let keystore =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/keystore/UTC--2022-12-20T10-30-43.591916000Z--ec554aeafe75601aaab43bd4621a22284db566c2");
    let mut command = Command::new("sh");
    command
        .env("CAST_BIN", env!("CARGO_BIN_EXE_cast"))
        .env("KEYSTORE", keystore)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .args(["-c", r#"cat "$KEYSTORE" | "$CAST_BIN" wallet address --keystore /dev/stdin"#]);

    let mut session = spawn_with_options(
        command,
        Options {
            timeout_ms: Some(30_000),
            strip_ansi_escape_codes: true,
            encoding: Encoding::UTF8,
        },
    )
    .unwrap();

    session.exp_string("Enter keystore password:").unwrap();
    session.send_line("keystorepassword").unwrap();
    let output = session.exp_eof().unwrap();
    assert!(
        matches!(session.process.wait().unwrap(), WaitStatus::Exited(_, 0)),
        "cast command failed: {output}"
    );
    assert!(
        output.contains("0xeC554aeAFE75601AaAb43Bd4621A22284dB566C2"),
        "missing keystore address: {output}"
    );
}

// Tests that `cast wallet remove` can successfully remove a keystore file and validates password.
#[casttest]
fn wallet_remove_keystore_with_unsafe_password(prj: _, cmd: _) {
    let keystore_path = prj.root().join("keystore");

    cmd.set_current_dir(prj.root());

    let account_name = "testAccount";

    // Default Anvil private key
    let test_private_key =
        b256!("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");

    // import private key
    cmd.cast_fuse()
        .args([
            "wallet",
            "import",
            account_name,
            "--private-key",
            &test_private_key.to_string(),
            "-k",
            "keystore",
            "--unsafe-password",
            "test",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
`testAccount` keystore was saved successfully. [ADDRESS]

"#]]);

    // check that the keystore file was created
    let keystore_file = keystore_path.join(account_name);

    assert!(keystore_file.exists());
    // Remove the wallet
    cmd.cast_fuse()
        .args([
            "wallet",
            "remove",
            "--name",
            account_name,
            "--dir",
            keystore_path.to_str().unwrap(),
            "--unsafe-password",
            "test",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
`testAccount` keystore was removed successfully.

"#]]);

    assert!(!keystore_file.exists());
}

// `cast wallet import` treats ACCOUNT_NAME as a file name under the keystore dir.
// A path segment would write the encrypted keystore outside that directory.
#[casttest]
fn wallet_import_rejects_path_account_name(prj: _, cmd: _) {
    let keystore_dir = prj.root().join("keystore");
    fs::create_dir_all(&keystore_dir).unwrap();
    let escaped = prj.root().join("pwned_foundry_alias");

    cmd.set_current_dir(prj.root());
    cmd.args([
        "wallet",
        "import",
        "../pwned_foundry_alias",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--keystore-dir",
        keystore_dir.to_str().unwrap(),
        "--unsafe-password",
        "test",
    ])
    .assert_failure()
    .stdout_eq(str![""])
    .stderr_eq(str![[r#"
Error: account name must be a single path segment

"#]]);

    assert!(!escaped.exists());
    assert!(!keystore_dir.join("../pwned_foundry_alias").exists());
}

// Tests that `cast wallet list` outputs the local accounts.
#[casttest]
fn wallet_list_local_accounts(prj: _, cmd: _) {
    let keystore_path = prj.root().join("keystore");
    fs::create_dir_all(&keystore_path).unwrap();
    cmd.set_current_dir(prj.root());

    // empty results
    cmd.cast_fuse()
        .args(["wallet", "list", "--dir", "keystore"])
        .assert_success()
        .stdout_eq(str![""]);

    // create 10 wallets
    cmd.cast_fuse()
        .args(["wallet", "new", "keystore", "-n", "10", "--unsafe-password", "test"])
        .assert_success()
        .stdout_eq(str![[r#"
0x[..]
0x[..]
0x[..]
0x[..]
0x[..]
0x[..]
0x[..]
0x[..]
0x[..]
0x[..]

"#]])
        .stderr_eq(str![[r#"
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]
Created new encrypted keystore file: [..]
[ADDRESS]

"#]]);

    fs::write(
        keystore_path.join("ignored.touchid"),
        valid_touch_id_sidecar_fixture(1, "user-presence"),
    )
    .unwrap();

    // Test listing new wallets while omitting the Touch ID sidecar.
    cmd.cast_fuse().args(["wallet", "list", "--dir", "keystore"]).assert_success().stdout_eq(str![
        [r#"
[..] (Local)
[..] (Local)
[..] (Local)
[..] (Local)
[..] (Local)
[..] (Local)
[..] (Local)
[..] (Local)
[..] (Local)
[..] (Local)

"#]
    ]);
}

// Tests that `cast wallet list --json --dir` wraps local accounts in the shared envelope.
#[casttest]
fn wallet_list_local_accounts_json(prj: _, cmd: _) {
    let keystore_path = prj.root().join("keystore");
    fs::create_dir_all(&keystore_path).unwrap();
    cmd.set_current_dir(prj.root());

    cmd.args(["wallet", "new", "keystore", "--unsafe-password", "test"]).assert_success();
    fs::write(
        keystore_path.join("ignored.touchid"),
        valid_touch_id_sidecar_fixture(1, "user-presence"),
    )
    .unwrap();

    cmd.cast_fuse()
        .args(["wallet", "list", "--json", "--dir", "keystore"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [
    {
      "address": "{...}",
      "source": "Local"
    }
  ],
  "errors": [],
  "warnings": []
}

"#]]
            .is_json(),
        );
}

// tests that `cast wallet list` preserves custom keystore names
#[casttest]
fn wallet_list_named_local_account(prj: _, cmd: _) {
    let keystore_path = prj.root().join("keystore");
    fs::create_dir_all(&keystore_path).unwrap();
    fs::write(keystore_path.join("my_account"), "{}").unwrap();
    cmd.set_current_dir(prj.root());

    cmd.cast_fuse().args(["wallet", "list", "--dir", "keystore"]).assert_success().stdout_eq(str![
        [r#"
my_account (Local)

"#]
    ]);

    cmd.cast_fuse()
        .args(["wallet", "list", "--json", "--dir", "keystore"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [
    {
      "address": "my_account",
      "source": "Local"
    }
  ],
  "errors": [],
  "warnings": []
}

"#]]
            .is_json(),
        );
}

// tests that `cast wallet vanity --json --nonce` wraps wallet and contract address output
#[casttest]
fn wallet_vanity_json_nonce_contract_address(cmd: _) {
    cmd.args(["wallet", "vanity", "--starts-with", ".", "--nonce", "1", "--json"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": {
    "address": "{...}",
    "private_key": "{...}",
    "contract_address": "{...}"
  },
  "errors": [],
  "warnings": []
}

"#]]
            .is_json(),
        );
}

// tests that `cast wallet vanity` rejects a prefix and suffix that no address can match instead of
// generating wallets forever
#[casttest]
fn wallet_vanity_rejects_conflicting_patterns(cmd: _) {
    cmd.args([
        "wallet",
        "vanity",
        "--starts-with",
        "0000000000000000000000",
        "--ends-with",
        "ffffffffffffffffffff",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: no address can start with 0000000000000000000000 and end with ffffffffffffffffffff

"#]]);
}

// tests that `cast wallet import` creates a keystore for a private key and that `cast wallet
// decrypt-keystore` can access it
#[casttest]
fn wallet_import_and_decrypt(prj: _, cmd: _) {
    let keystore_path = prj.root().join("keystore");

    cmd.set_current_dir(prj.root());

    let account_name = "testAccount";

    // Default Anvil private key
    let test_private_key =
        b256!("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");

    // import private key
    cmd.cast_fuse()
        .args([
            "wallet",
            "import",
            account_name,
            "--private-key",
            &test_private_key.to_string(),
            "-k",
            "keystore",
            "--unsafe-password",
            "test",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
`testAccount` keystore was saved successfully. [ADDRESS]

"#]]);

    // check that the keystore file was created
    let keystore_file = keystore_path.join(account_name);

    assert!(keystore_file.exists());
    #[cfg(unix)]
    assert_eq!(fs::metadata(&keystore_file).unwrap().permissions().mode() & 0o777, 0o600);

    // decrypt the keystore file
    let decrypt_output = cmd.cast_fuse().args([
        "wallet",
        "decrypt-keystore",
        account_name,
        "-k",
        "keystore",
        "--unsafe-password",
        "test",
    ]);

    // get the PK out of the output (last word in the output)
    let decrypt_output = decrypt_output.assert_success().get_output().stdout_lossy();
    let private_key_string = decrypt_output.split_whitespace().last().unwrap();
    // check that the decrypted private key matches the imported private key
    let decrypted_private_key = B256::from_str(private_key_string).unwrap();
    // the form
    assert_eq!(decrypted_private_key, test_private_key);
}

// tests that `cast wallet change-password` can successfully change the password of a keystore file
#[casttest]
fn wallet_change_password(prj: _, cmd: _) {
    let keystore_path = prj.root().join("keystore");

    cmd.set_current_dir(prj.root());

    let account_name = "testAccount";

    // Default Anvil private key
    let test_private_key =
        b256!("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");

    // import private key with initial password
    cmd.cast_fuse()
        .args([
            "wallet",
            "import",
            account_name,
            "--private-key",
            &test_private_key.to_string(),
            "-k",
            "keystore",
            "--unsafe-password",
            "old_password",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
`testAccount` keystore was saved successfully. [ADDRESS]

"#]]);

    // check that the keystore file was created
    let keystore_file = keystore_path.join(account_name);
    assert!(keystore_file.exists());

    // keystores from earlier versions can be readable by other users
    #[cfg(unix)]
    fs::set_permissions(&keystore_file, fs::Permissions::from_mode(0o644)).unwrap();

    // change the password
    cmd.cast_fuse()
        .args([
            "wallet",
            "change-password",
            account_name,
            "--keystore-dir",
            "keystore",
            "--unsafe-password",
            "old_password",
            "--unsafe-new-password",
            "new_password",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
Password for keystore `testAccount` was changed successfully. [ADDRESS]

"#]])
        .stderr_eq(str![""]);

    // the rewritten keystore is restricted to its owner
    #[cfg(unix)]
    assert_eq!(fs::metadata(&keystore_file).unwrap().permissions().mode() & 0o777, 0o600);

    // verify the old password no longer works
    cmd.cast_fuse()
        .args([
            "wallet",
            "decrypt-keystore",
            account_name,
            "-k",
            "keystore",
            "--unsafe-password",
            "old_password",
        ])
        .assert_failure();

    // verify the new password works
    let decrypt_output = cmd.cast_fuse().args([
        "wallet",
        "decrypt-keystore",
        account_name,
        "-k",
        "keystore",
        "--unsafe-password",
        "new_password",
    ]);

    // get the PK out of the output (last word in the output)
    let decrypt_output = decrypt_output.assert_success().get_output().stdout_lossy();
    let private_key_string = decrypt_output.split_whitespace().last().unwrap();

    // check that the decrypted private key matches the imported private key
    let decrypted_private_key = B256::from_str(private_key_string).unwrap();
    assert_eq!(decrypted_private_key, test_private_key);
}

// HOME does not override the default keystore directory on Windows.
#[cfg(not(windows))]
#[casttest]
fn wallet_list_remote_signers_skip_local_accounts(prj: _, cmd: _) {
    let keystores = prj.root().join(".foundry/keystores");
    fs::create_dir_all(&keystores).unwrap();
    fs::write(keystores.join("local-account"), "").unwrap();

    cmd.env("HOME", prj.root());
    cmd.args(["wallet", "list"]).assert_success().stdout_eq(str![[r#"
local-account (Local)

"#]]);

    cmd.cast_fuse();
    cmd.env("HOME", prj.root());
    cmd.unset_env("TURNKEY_API_PRIVATE_KEY");
    cmd.args(["wallet", "list", "--turnkey"]);
    if cfg!(feature = "turnkey") {
        cmd.assert_failure().stdout_eq(str![""]).stderr_eq(str![[r#"
Error: environment variable not found

"#]]);
        cmd.cast_fuse().unset_env("TURNKEY_API_PRIVATE_KEY");
        cmd.args(["wallet", "list", "--turnkey", "--json"])
            .assert_json_stdout_with_status(
                false,
                str![[r#"
{
  "schema_version": 1,
  "success": false,
  "data": null,
  "errors": [{"level": "error", "code": "cast.error", "message": "environment variable not found"}],
  "warnings": []
}
"#]],
            )
            .stderr_eq(str![""]);
    } else {
        cmd.assert_success().stdout_eq(str![""]).stderr_eq(str![""]);
    }

    cmd.cast_fuse();
    cmd.env("HOME", prj.root());
    cmd.unset_env("AZURE_KEY_VAULT_KEY_IDS");
    cmd.unset_env("AZURE_KEY_VAULT_KEY_ID");
    cmd.args(["wallet", "list", "--azure"]);
    if cfg!(feature = "azure-key-vault") {
        cmd.assert_failure().stdout_eq(str![""]).stderr_eq(str![[r#"
Error: environment variable not found

"#]]);
    } else {
        cmd.assert_success().stdout_eq(str![""]).stderr_eq(str![""]);
    }
}

#[cfg(feature = "turnkey")]
#[casttest]
fn wallet_list_turnkey(cmd: _) {
    for json in [false, true] {
        cmd.cast_fuse();
        cmd.envs([
            (
                "TURNKEY_API_PRIVATE_KEY",
                "0000000000000000000000000000000000000000000000000000000000000001",
            ),
            ("TURNKEY_ORGANIZATION_ID", "test-organization"),
            ("TURNKEY_ADDRESS", "0x000000000000000000000000000000000000dEaD"),
        ]);
        cmd.args(["wallet", "list", "--turnkey"]);
        if json {
            cmd.arg("--json").assert_json_stdout(str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [{"address": "0x000000000000000000000000000000000000dEaD", "source": "Turnkey"}],
  "errors": [],
  "warnings": []
}
"#]]);
        } else {
            cmd.assert_success().stdout_eq(str![[r#"
0x000000000000000000000000000000000000dEaD (Turnkey)

"#]]);
        }
    }
}

#[casttest]
fn wallet_list_invalid_directory(prj: _, cmd: _) {
    let file = prj.root().join("not-a-directory");
    fs::write(&file, "").unwrap();
    for path in [prj.root().join("missing-keystores"), file] {
        for json in [false, true] {
            cmd.cast_fuse().args(["wallet", "list", "--dir"]).arg(&path);
            if json {
                cmd.arg("--json")
                    .assert_json_stdout_with_status(
                        false,
                        str![[r#"
{
  "schema_version": 1,
  "success": false,
  "data": null,
  "errors": [{"level": "error", "code": "cast.error", "message": "[..]"}],
  "warnings": []
}
"#]],
                    )
                    .stderr_eq(str![""]);
            } else {
                cmd.assert_failure().stdout_eq(str![""]).stderr_eq(str![[r#"
Error: [..]
...
"#]]);
            }
        }
    }
}

// HOME does not override the default keystore directory on Windows.
#[cfg(not(windows))]
#[casttest]
fn wallet_list_creates_missing_default_directory(prj: _, cmd: _) {
    let keystores = prj.root().join(".foundry/keystores");
    assert!(!keystores.exists());
    cmd.env("HOME", prj.root());
    cmd.args(["wallet", "list", "--dir", "--json"]).assert_json_stdout(str![[r#"
{
  "schema_version": 1,
  "success": true,
  "data": [],
  "errors": [],
  "warnings": []
}
"#]]);
    assert!(keystores.is_dir());
}

#[casttest]
fn malformed_dotenv_warns_without_exposing_values(prj: _, cmd: _) {
    fs::write(prj.root().join(".env"), "FIRST=one\nSECRET=\"sensitive-value\nAFTER=two\n").unwrap();
    cmd.args([
        "wallet",
        "address",
        "--private-key",
        "0000000000000000000000000000000000000000000000000000000000000001",
    ])
    .assert_success()
    .stdout_eq("0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\n")
    .stderr_eq(str![[r#"
Warning: Failed to load [..]/.env: invalid syntax; remaining variables were not loaded

"#]]);
}

#[casttest]
fn malformed_dotenv_quiet_suppresses_warning(prj: _, cmd: _) {
    fs::write(prj.root().join(".env"), "FIRST=one\nSECRET=\"sensitive-value\nAFTER=two\n").unwrap();
    cmd.args([
        "--quiet",
        "wallet",
        "address",
        "--private-key",
        "0000000000000000000000000000000000000000000000000000000000000001",
    ])
    .assert_success()
    .stdout_eq("")
    .stderr_eq("");
}
