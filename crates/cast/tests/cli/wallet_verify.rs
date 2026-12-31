//! Tests for `cast wallet verify` with contract signers (ERC-1271 and ERC-6492).

use anvil::NodeConfig;
use foundry_test_utils::{TestCommand, str, util::OutputExt};

/// First Anvil account, which deploys the account and the factory.
const PK1: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
/// Second Anvil account, the owner of every smart account.
const PK2: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const ADDR2: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
/// Third Anvil account, which delegates to the smart account code with EIP-7702.
const PK3: &str = "0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";
const ADDR3: &str = "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC";
/// Fourth Anvil account, which delegates to code without a working `isValidSignature`.
const PK4: &str = "0x7c852118294e51e653712a81e05800f419141751be58f605c371e15141b007a6";
const ADDR4: &str = "0x90F79bf6EB2c4f870365E785982E1f101E93b906";
/// `TestSmartAccount` owned by ADDR2, deployed by the first account with nonce 0.
const ACCOUNT: &str = "0x5FbDB2315678afecb367f032d93F642f64180aa3";
/// `TestDirtyAccount` in the ERC-1271 test and `TestSmartAccountFactory` in the ERC-6492 test,
/// deployed by the first account with nonce 1.
const DIRTY: &str = "0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512";
const FACTORY: &str = DIRTY;
const SALT: &str = "0x0000000000000000000000000000000000000000000000000000000000000001";
const ERC6492_MAGIC: &str = "6492649264926492649264926492649264926492649264926492649264926492";
const TYPED_DATA: &str = r#"{"types":{"EIP712Domain":[{"name":"name","type":"string"},{"name":"chainId","type":"uint256"}],"Message":[{"name":"data","type":"string"}]},"primaryType":"Message","domain":{"name":"test","chainId":"31337"},"message":{"data":"hello"}}"#;

fn output(cmd: &mut TestCommand, args: &[&str]) -> String {
    cmd.cast_fuse().args(args).assert_success().get_output().stdout_lossy().trim().to_string()
}

/// Runs `cast wallet verify`, with an RPC only when `args` passes one.
fn verify<'a>(cmd: &'a mut TestCommand, args: &[&str]) -> &'a mut TestCommand {
    cmd.cast_fuse().unset_env("ETH_RPC_URL");
    cmd.unset_env("FOUNDRY_ETH_RPC_URL");
    cmd.args(["wallet", "verify"]).args(args)
}

#[forgetest]
async fn wallet_verify_erc1271(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("TestSmartAccount.sol", include_str!("../fixtures/TestSmartAccount.sol"));
    cmd.args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .args(["src/TestSmartAccount.sol:TestSmartAccount", "--constructor-args", ADDR2])
        .assert_success();
    cmd.forge_fuse()
        .args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .arg("src/TestSmartAccount.sol:TestDirtyAccount")
        .assert_success();

    // The owner signs for the account; the account's `isValidSignature` gets the EIP-191 hash.
    let sig = output(&mut cmd, &["wallet", "sign", "--private-key", PK2, "hello"]);
    verify(&mut cmd, &["-a", ACCOUNT, "hello", &sig, "--rpc-url", rpc]).assert_success().stdout_eq(
        str![[r#"
Validation succeeded. Address 0x5FbDB2315678afecb367f032d93F642f64180aa3 signed this message.

"#]],
    );
    cmd.cast_fuse()
        .args(["--json", "wallet", "verify", "-a", ACCOUNT, "hello", &sig, "--rpc-url", rpc])
        .assert_success()
        .stdout_eq(str![[r#"
{"schema_version":1,"success":true,"data":{"address":"0x5fbdb2315678afecb367f032d93f642f64180aa3","result":true},"errors":[],"warnings":[]}

"#]]);

    // A signature over another message, or by a key that is not the owner, fails.
    verify(&mut cmd, &["-a", ACCOUNT, "other msg", &sig, "--rpc-url", rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Validation failed. Address 0x5FbDB2315678afecb367f032d93F642f64180aa3 did not sign this message.

"#]]);
    let other = output(&mut cmd, &["wallet", "sign", "--private-key", PK3, "hello"]);
    verify(&mut cmd, &["-a", ACCOUNT, "hello", &other, "--rpc-url", rpc]).assert_failure();
    // The account reverts on a malformed signature, which also fails verification.
    verify(&mut cmd, &["-a", ACCOUNT, "hello", "0x1234", "--rpc-url", rpc]).assert_failure().stderr_eq(
        str![[r#"
Error: Validation failed. Address 0x5FbDB2315678afecb367f032d93F642f64180aa3 did not sign this message.

"#]],
    );
    // Only the magic value as a whole ABI word is valid.
    verify(&mut cmd, &["-a", DIRTY, "hello", &sig, "--rpc-url", rpc]).assert_failure().stderr_eq(
        str![[r#"
Error: Validation failed. Address 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512 did not sign this message.

"#]],
    );
    // An address without code is still checked with ecrecover when there is an RPC.
    verify(&mut cmd, &["-a", ADDR2, "hello", &sig, "--rpc-url", rpc]).assert_success();
    verify(&mut cmd, &["-a", ADDR2, "other msg", &sig, "--rpc-url", rpc]).assert_failure();
    // An RPC that does not answer leaves the signature to the local check.
    verify(&mut cmd, &["-a", ADDR2, "hello", &sig, "--rpc-url", "http://127.0.0.1:1"])
        .assert_success()
        .stdout_eq(str![[r#"
Validation succeeded. Address 0x70997970C51812dc3A010C7d01b50e0d17dc79C8 signed this message.

"#]])
        .stderr_eq(str![[r#"
Warning: could not get the code of 0x70997970C51812dc3A010C7d01b50e0d17dc79C8 from the RPC; [..]; verifying the signature locally

"#]]);
    // Without an RPC, only the ECDSA signer is checked.
    verify(&mut cmd, &["-a", ACCOUNT, "hello", &sig]).assert_failure().stderr_eq(str![[r#"
Error: Validation failed. Address 0x5FbDB2315678afecb367f032d93F642f64180aa3 did not sign this message.

"#]]);

    // Typed data and raw hashes reach `isValidSignature` as the hash that was signed.
    let sig = output(&mut cmd, &["wallet", "sign", "--private-key", PK2, "--data", TYPED_DATA]);
    verify(&mut cmd, &["-a", ACCOUNT, "--data", TYPED_DATA, &sig, "--rpc-url", rpc])
        .assert_success();
    let hash = output(&mut cmd, &["keccak", "hello"]);
    let sig = output(&mut cmd, &["wallet", "sign", "--private-key", PK2, "--no-hash", &hash]);
    verify(&mut cmd, &["-a", ACCOUNT, "--no-hash", &hash, &sig, "--rpc-url", rpc]).assert_success();
    verify(&mut cmd, &["-a", ACCOUNT, "hello", &sig, "--rpc-url", rpc]).assert_failure();

    // An EOA delegated to the account code with EIP-7702 accepts the owner's signature through
    // ERC-1271, and the signature of its own key, which the account code rejects, as before.
    cmd.cast_fuse()
        .args(["send", "--auth", ACCOUNT, "--force", "--private-key", PK3, "--rpc-url", rpc])
        .assert_success();
    assert_eq!(
        output(&mut cmd, &["code", ADDR3, "--rpc-url", rpc]),
        format!("0xef0100{}", ACCOUNT[2..].to_lowercase())
    );
    let sig = output(&mut cmd, &["wallet", "sign", "--private-key", PK2, "hello"]);
    verify(&mut cmd, &["-a", ADDR3, "hello", &sig, "--rpc-url", rpc]).assert_success().stdout_eq(
        str![[r#"
Validation succeeded. Address 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC signed this message.

"#]],
    );
    verify(&mut cmd, &["-a", ADDR3, "other msg", &sig, "--rpc-url", rpc]).assert_failure();
    verify(&mut cmd, &["-a", ADDR3, "hello", &other, "--rpc-url", rpc]).assert_success();
    verify(&mut cmd, &["-a", ADDR3, "other msg", &other, "--rpc-url", rpc]).assert_failure();

    // So does an EOA delegated to code that does not answer ERC-1271 with the magic value.
    cmd.cast_fuse()
        .args(["send", "--auth", DIRTY, "--force", "--private-key", PK4, "--rpc-url", rpc])
        .assert_success();
    let own = output(&mut cmd, &["wallet", "sign", "--private-key", PK4, "hello"]);
    verify(&mut cmd, &["-a", ADDR4, "hello", &own, "--rpc-url", rpc]).assert_success();
    verify(&mut cmd, &["-a", ADDR4, "hello", &sig, "--rpc-url", rpc]).assert_failure();
}

#[forgetest]
async fn wallet_verify_erc6492(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = &handle.http_endpoint();
    foundry_test_utils::util::initialize(prj.root());
    prj.add_source("TestSmartAccount.sol", include_str!("../fixtures/TestSmartAccount.sol"));
    cmd.args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .args(["src/TestSmartAccount.sol:TestSmartAccount", "--constructor-args", ADDR2])
        .assert_success();
    cmd.forge_fuse()
        .args(["create", "--private-key", PK1, "--rpc-url", rpc, "--broadcast"])
        .arg("src/TestSmartAccount.sol:TestSmartAccountFactory")
        .assert_success();

    let call =
        ["call", FACTORY, "predict(address,bytes32)(address)", ADDR2, SALT, "--rpc-url", rpc];
    let account = output(&mut cmd, &call);
    assert_eq!(output(&mut cmd, &["code", &account, "--rpc-url", rpc]), "0x");

    // The owner's signature, wrapped with the factory call that deploys the account.
    let sig = output(&mut cmd, &["wallet", "sign", "--private-key", PK2, "hello"]);
    let deploy = output(&mut cmd, &["calldata", "deploy(address,bytes32)", ADDR2, SALT]);
    let wrapped =
        output(&mut cmd, &["abi-encode", "f(address,bytes,bytes)", FACTORY, &deploy, &sig]);
    let wrapped = format!("{wrapped}{ERC6492_MAGIC}");

    verify(&mut cmd, &["-a", &account, "hello", &wrapped, "--rpc-url", rpc])
        .assert_success()
        .stdout_eq(format!("Validation succeeded. Address {account} signed this message.\n"));
    verify(&mut cmd, &["-a", &account, "other msg", &wrapped, "--rpc-url", rpc])
        .assert_failure()
        .stderr_eq(format!(
            "Error: Validation failed. Address {account} did not sign this message.\n"
        ));
    // A factory call that fails to deploy the account is an error.
    let broken =
        output(&mut cmd, &["abi-encode", "f(address,bytes,bytes)", ACCOUNT, &deploy, &sig]);
    verify(&mut cmd, &["-a", &account, "hello", &format!("{broken}{ERC6492_MAGIC}")])
        .args(["--rpc-url", rpc])
        .assert_failure()
        .stderr_eq(format!(
            "Error: the ERC-6492 factory call did not deploy {account}: no revert data\n"
        ));
    // The simulated deployment does not deploy the account.
    assert_eq!(output(&mut cmd, &["code", &account, "--rpc-url", rpc]), "0x");
    verify(&mut cmd, &["-a", &account, "hello", &wrapped]).assert_failure().stderr_eq(str![[r#"
Error: verifying an ERC-6492 signature requires an RPC; pass --rpc-url

"#]]);

    // Once the account is deployed, the wrapped signature and the plain one both verify.
    cmd.cast_fuse()
        .args(["send", FACTORY, "deploy(address,bytes32)", ADDR2, SALT])
        .args(["--private-key", PK1, "--rpc-url", rpc])
        .assert_success();
    verify(&mut cmd, &["-a", &account, "hello", &wrapped, "--rpc-url", rpc]).assert_success();
    verify(&mut cmd, &["-a", &account, "hello", &sig, "--rpc-url", rpc]).assert_success();
    verify(&mut cmd, &["-a", &account, "other msg", &wrapped, "--rpc-url", rpc]).assert_failure();
}
