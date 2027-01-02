//! CLI tests for storage commands.

use super::*;
use alloy_primitives::map::HashMap;
use axum::{Json, Router, extract::Query, routing::get};
use foundry_test_utils::{TestCommand, util::SOLC_VERSION};

// test that `cast impl` works correctly for both the implementation slot and the beacon slot
#[casttest]
fn impl_slot(cmd: _) {
    let eth_rpc_url = next_http_archive_rpc_url();

    // Call `cast impl` for the implementation slot (AAVE Proxy)
    cmd.args([
        "impl",
        "0x4965f6FA20fE9728deCf5165016fc338a5a85aBF",
        "--rpc-url",
        eth_rpc_url.as_str(),
        "--block",
        "21422087",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0xb61306c8eb34a2104d9eb8d84f1bb1001067fa4b

"#]]);
}

#[casttest]
fn impl_slot_beacon(cmd: _) {
    let eth_rpc_url = next_http_archive_rpc_url();

    // Call `cast impl` for the beacon slot
    cmd.args([
        "impl",
        "0xc63d9f0040d35f328274312fc8771a986fc4ba86",
        "--beacon",
        "--rpc-url",
        eth_rpc_url.as_str(),
        "--block",
        "21422087",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
0xa748ae65ba11606492a9c57effa0d4b7be551ec2

"#]]);
}

#[casttest]
fn storage(cmd: _) {
    let rpc = next_http_archive_rpc_url();
    cmd.args(["storage", "vitalik.eth", "1", "--rpc-url", &rpc]).assert_success().stdout_eq(str![
        [r#"
0x0000000000000000000000000000000000000000000000000000000000000000

"#]
    ]);

    let rpc = next_http_archive_rpc_url();
    cmd.cast_fuse()
        .args(["storage", "vitalik.eth", "0x01", "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
0x0000000000000000000000000000000000000000000000000000000000000000

"#]]);

    let rpc = next_http_archive_rpc_url();
    let usdt = "0xdac17f958d2ee523a2206206994597c13d831ec7";
    let decimals_slot = "0x09";
    cmd.cast_fuse()
        .args(["storage", usdt, decimals_slot, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
0x0000000000000000000000000000000000000000000000000000000000000006

"#]]);

    let rpc = next_http_archive_rpc_url();
    let total_supply_slot = "0x01";
    let block_before = "4634747";
    let block_after = "4634748";
    cmd.cast_fuse()
        .args(["storage", usdt, total_supply_slot, "--rpc-url", &rpc, "--block", block_before])
        .assert_success()
        .stdout_eq(str![[r#"
0x0000000000000000000000000000000000000000000000000000000000000000

"#]]);

    let rpc = next_http_archive_rpc_url();
    cmd.cast_fuse()
        .args(["storage", usdt, total_supply_slot, "--rpc-url", &rpc, "--block", block_after])
        .assert_success()
        .stdout_eq(str![[r#"
0x000000000000000000000000000000000000000000000000000000174876e800

"#]]);

    let decimal_slot_offset_from_total_supply_slot = "0x08";
    let decimal_slot_offset_from_total_supply_slot_uint = "8";
    let rpc = next_http_archive_rpc_url();
    cmd.cast_fuse()
        .args([
            "storage",
            usdt,
            total_supply_slot,
            decimal_slot_offset_from_total_supply_slot,
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .stdout_eq(str![[r#"
0x0000000000000000000000000000000000000000000000000000000000000006

"#]]);

    let rpc = next_http_archive_rpc_url();
    cmd.cast_fuse()
        .args([
            "storage",
            usdt,
            total_supply_slot,
            decimal_slot_offset_from_total_supply_slot_uint,
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .stdout_eq(str![[r#"
0x0000000000000000000000000000000000000000000000000000000000000006

"#]]);
}

#[casttest]
fn flaky_storage_with_valid_solc_version_1(cmd: _) {
    cmd.args([
        "storage",
        "0x13b0D85CcB8bf860b6b79AF3029fCA081AE9beF2",
        "--solc-version",
        "0.8.10",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
    ])
    .assert_success();
}

#[casttest]
fn flaky_storage_with_valid_solc_version_2(cmd: _) {
    cmd.args([
        "storage",
        "0x13b0D85CcB8bf860b6b79AF3029fCA081AE9beF2",
        "--solc-version",
        "0.8.23",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
    ])
    .assert_success();
}

#[casttest]
fn flaky_storage_with_invalid_solc_version_1(cmd: _) {
    let output = cmd
        .args([
            "storage",
            "0x13b0D85CcB8bf860b6b79AF3029fCA081AE9beF2",
            "--solc-version",
            "0.4.0",
            "--rpc-url",
            next_http_archive_rpc_url().as_str(),
            "--etherscan-api-key",
            next_etherscan_api_key().as_str(),
        ])
        .assert_failure()
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8_lossy(&output);
    assert!(
        stderr.contains(
            "Warning: The provided --solc-version is 0.4.0 while the minimum version for storage layouts is 0.6.5"
        ),
        "stderr did not contain expected warning. Full stderr:\n{stderr}"
    );
}

#[casttest]
fn flaky_storage_with_invalid_solc_version_2(cmd: _) {
    cmd.args([
        "storage",
        "0x13b0D85CcB8bf860b6b79AF3029fCA081AE9beF2",
        "--solc-version",
        "0.8.2",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: Encountered invalid compiler version in contracts/Create2Deployer.sol: No compiler version exists that matches the version requirement: ^0.8.9

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/6319>
#[casttest]
fn flaky_storage_layout_simple(cmd: _) {
    cmd.args([
        "storage",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--block",
        "21034138",
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
        "0x13b0D85CcB8bf860b6b79AF3029fCA081AE9beF2",
    ])
    .assert_success()
    .stdout_eq(str![[r#"

╭---------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-----------------------------------------------╮
| Name    | Type    | Slot | Offset | Bytes | Value | Hex Value                                                          | Contract                                      |
+========================================================================================================================================================================+
| _owner  | address | 0    | 0      | 20    | 0     | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/Create2Deployer.sol:Create2Deployer |
|---------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-----------------------------------------------|
| _paused | bool    | 0    | 20     | 1     | 0     | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/Create2Deployer.sol:Create2Deployer |
╰---------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-----------------------------------------------╯


"#]]);
}

// <https://github.com/foundry-rs/foundry/pull/9332>
#[casttest]
fn flaky_storage_layout_simple_json(cmd: _) {
    cmd.args([
        "storage",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--block",
        "21034138",
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
        "0x13b0D85CcB8bf860b6b79AF3029fCA081AE9beF2",
        "--json",
    ])
    .assert_success()
    .stdout_eq(file!["../fixtures/storage_layout_simple.json": Json]);
}

// <https://github.com/foundry-rs/foundry/issues/6319>
#[casttest]
fn flaky_storage_layout_complex(cmd: _) {
    cmd.args([
        "storage",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--block",
        "21034138",
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
        "0xBA12222222228d8Ba445958a75a0704d566BF2C8",
    ])
    .assert_success()
    .stdout_eq(str![[r#"

╭-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------╮
| Name                          | Type                                                               | Slot | Offset | Bytes | Value                                            | Hex Value                                                          | Contract                        |
+======================================================================================================================================================================================================================================================================================+
| _status                       | uint256                                                            | 0    | 0      | 32    | 1                                                | 0x0000000000000000000000000000000000000000000000000000000000000001 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _generalPoolsBalances         | mapping(bytes32 => struct EnumerableMap.IERC20ToBytes32Map)        | 1    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _nextNonce                    | mapping(address => uint256)                                        | 2    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _paused                       | bool                                                               | 3    | 0      | 1     | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _authorizer                   | contract IAuthorizer                                               | 3    | 1      | 20    | 549683469959765988649777481110995959958745616871 | 0x0000000000000000000000006048a8c631fb7e77eca533cf9c29784e482391e7 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _approvedRelayers             | mapping(address => mapping(address => bool))                       | 4    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _isPoolRegistered             | mapping(bytes32 => bool)                                           | 5    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _nextPoolNonce                | uint256                                                            | 6    | 0      | 32    | 1760                                             | 0x00000000000000000000000000000000000000000000000000000000000006e0 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _minimalSwapInfoPoolsBalances | mapping(bytes32 => mapping(contract IERC20 => bytes32))            | 7    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _minimalSwapInfoPoolsTokens   | mapping(bytes32 => struct EnumerableSet.AddressSet)                | 8    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _twoTokenPoolTokens           | mapping(bytes32 => struct TwoTokenPoolsBalance.TwoTokenPoolTokens) | 9    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _poolAssetManagers            | mapping(bytes32 => mapping(contract IERC20 => address))            | 10   | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
|-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------|
| _internalTokenBalance         | mapping(address => mapping(contract IERC20 => uint256))            | 11   | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
╰-------------------------------+--------------------------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+---------------------------------╯


"#]]);
}

#[casttest]
fn flaky_storage_layout_complex_md(cmd: _) {
    cmd.args([
        "storage",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--block",
        "21034138",
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
        "0xBA12222222228d8Ba445958a75a0704d566BF2C8",
        "--md",
    ])
    .assert_success()
    .stdout_eq(str![[r#"

| Name                          | Type                                                               | Slot | Offset | Bytes | Value                                            | Hex Value                                                          | Contract                        |
|-------------------------------|--------------------------------------------------------------------|------|--------|-------|--------------------------------------------------|--------------------------------------------------------------------|---------------------------------|
| _status                       | uint256                                                            | 0    | 0      | 32    | 1                                                | 0x0000000000000000000000000000000000000000000000000000000000000001 | contracts/vault/Vault.sol:Vault |
| _generalPoolsBalances         | mapping(bytes32 => struct EnumerableMap.IERC20ToBytes32Map)        | 1    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _nextNonce                    | mapping(address => uint256)                                        | 2    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _paused                       | bool                                                               | 3    | 0      | 1     | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _authorizer                   | contract IAuthorizer                                               | 3    | 1      | 20    | 549683469959765988649777481110995959958745616871 | 0x0000000000000000000000006048a8c631fb7e77eca533cf9c29784e482391e7 | contracts/vault/Vault.sol:Vault |
| _approvedRelayers             | mapping(address => mapping(address => bool))                       | 4    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _isPoolRegistered             | mapping(bytes32 => bool)                                           | 5    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _nextPoolNonce                | uint256                                                            | 6    | 0      | 32    | 1760                                             | 0x00000000000000000000000000000000000000000000000000000000000006e0 | contracts/vault/Vault.sol:Vault |
| _minimalSwapInfoPoolsBalances | mapping(bytes32 => mapping(contract IERC20 => bytes32))            | 7    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _minimalSwapInfoPoolsTokens   | mapping(bytes32 => struct EnumerableSet.AddressSet)                | 8    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _twoTokenPoolTokens           | mapping(bytes32 => struct TwoTokenPoolsBalance.TwoTokenPoolTokens) | 9    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _poolAssetManagers            | mapping(bytes32 => mapping(contract IERC20 => address))            | 10   | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |
| _internalTokenBalance         | mapping(address => mapping(contract IERC20 => uint256))            | 11   | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/vault/Vault.sol:Vault |


"#]]);
}

#[casttest]
fn flaky_storage_layout_complex_proxy(cmd: _) {
    cmd.args([
        "storage",
        "--rpc-url",
        next_rpc_endpoint(NamedChain::Sepolia).as_str(),
        "--block",
        "7857852",
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
        "0xE2588A9CAb7Ea877206E35f615a39f84a64A7A3b",
        "--proxy",
        "0x29fcb43b46531bca003ddc8fcb67ffe91900c762"
    ])
    .assert_success()
    .stdout_eq(str![[r#"

╭----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------╮
| Name                       | Type                                            | Slot | Offset | Bytes | Value                                            | Hex Value                                                          | Contract                    |
+============================================================================================================================================================================================================================================================+
| singleton                  | address                                         | 0    | 0      | 20    | 239704109775411986678417050956533140837380441954 | 0x00000000000000000000000029fcb43b46531bca003ddc8fcb67ffe91900c762 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| modules                    | mapping(address => address)                     | 1    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| owners                     | mapping(address => address)                     | 2    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| ownerCount                 | uint256                                         | 3    | 0      | 32    | 1                                                | 0x0000000000000000000000000000000000000000000000000000000000000001 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| threshold                  | uint256                                         | 4    | 0      | 32    | 1                                                | 0x0000000000000000000000000000000000000000000000000000000000000001 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| nonce                      | uint256                                         | 5    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| _deprecatedDomainSeparator | bytes32                                         | 6    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| signedMessages             | mapping(bytes32 => uint256)                     | 7    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/SafeL2.sol:SafeL2 |
|----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------|
| approvedHashes             | mapping(address => mapping(bytes32 => uint256)) | 8    | 0      | 32    | 0                                                | 0x0000000000000000000000000000000000000000000000000000000000000000 | contracts/SafeL2.sol:SafeL2 |
╰----------------------------+-------------------------------------------------+------+--------+-------+--------------------------------------------------+--------------------------------------------------------------------+-----------------------------╯


"#]]);
}

#[casttest]
fn flaky_storage_layout_complex_json(cmd: _) {
    cmd.args([
        "storage",
        "--rpc-url",
        next_http_archive_rpc_url().as_str(),
        "--block",
        "21034138",
        "--etherscan-api-key",
        next_etherscan_api_key().as_str(),
        "0xBA12222222228d8Ba445958a75a0704d566BF2C8",
        "--json",
    ])
    .assert_success()
    .stdout_eq(file!["../fixtures/storage_layout_complex.json": Json]);
}

#[casttest]
async fn storage_layout_local_proxy(prj: _, cmd: _) {
    prj.add_source(
        "Proxy",
        r#"
contract Proxy {
    fallback() external payable {
        assembly {
            let implementation := sload(0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc)
            calldatacopy(0, 0, calldatasize())
            let success := delegatecall(gas(), implementation, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(success) { revert(0, returndatasize()) }
            return(0, returndatasize())
        }
    }
}
"#,
    );
    prj.add_source(
        "Vault",
        r#"
contract Vault {
    address public owner;
    uint256 public totalDeposits;
}
"#,
    );

    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let proxy = Address::with_last_byte(0xaa);
    let implementation = Address::with_last_byte(0xbb);
    // An EIP-1167 clone of the implementation, which matches no local artifact.
    let clone = Address::with_last_byte(0xcc);

    for (address, name) in [(proxy, "Proxy"), (implementation, "Vault")] {
        let code = cmd
            .forge_fuse()
            .args(["inspect", name, "deployedBytecode"])
            .assert_success()
            .get_output()
            .stdout_lossy();
        api.anvil_set_code(address, Bytes::from_str(code.trim()).unwrap()).await.unwrap();
    }
    let clone_code = format!(
        "0x363d3d373d3d3d363d73{}5af43d82803e903d91602b57fd5bf3",
        hex::encode(implementation)
    );
    api.anvil_set_code(clone, Bytes::from_str(&clone_code).unwrap()).await.unwrap();
    for address in [proxy, clone] {
        api.anvil_set_storage_at(address, U256::ZERO, Address::with_last_byte(1).into_word())
            .await
            .unwrap();
        api.anvil_set_storage_at(address, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    }

    for address in [proxy, clone] {
        cmd.cast_fuse()
            .current_dir(prj.root())
            .args([
                "storage",
                &address.to_string(),
                "--proxy",
                &implementation.to_string(),
                "--rpc-url",
                &rpc,
            ])
            .assert_success()
            .stdout_eq(str![[r#"
No files changed, compilation skipped

╭---------------+---------+------+--------+-------+-------+--------------------------------------------------------------------+---------------------╮
| Name          | Type    | Slot | Offset | Bytes | Value | Hex Value                                                          | Contract            |
+====================================================================================================================================================+
| owner         | address | 0    | 0      | 20    | 1     | 0x0000000000000000000000000000000000000000000000000000000000000001 | src/Vault.sol:Vault |
|---------------+---------+------+--------+-------+-------+--------------------------------------------------------------------+---------------------|
| totalDeposits | uint256 | 1    | 0      | 32    | 42    | 0x000000000000000000000000000000000000000000000000000000000000002a | src/Vault.sol:Vault |
╰---------------+---------+------+--------+-------+-------+--------------------------------------------------------------------+---------------------╯


"#]]);
    }

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args([
            "storage",
            &proxy.to_string(),
            "--proxy",
            &implementation.to_string(),
            "--rpc-url",
            &rpc,
            "--json",
        ])
        .assert_json_stdout(str![[r#"
{
  "storage": [
    {
      "astId": 11,
      "contract": "src/Vault.sol:Vault",
      "label": "owner",
      "offset": 0,
      "slot": "0",
      "type": "t_address"
    },
    {
      "astId": 13,
      "contract": "src/Vault.sol:Vault",
      "label": "totalDeposits",
      "offset": 0,
      "slot": "1",
      "type": "t_uint256"
    }
  ],
  "types": {
    "t_address": {
      "encoding": "inplace",
      "label": "address",
      "numberOfBytes": "20"
    },
    "t_uint256": {
      "encoding": "inplace",
      "label": "uint256",
      "numberOfBytes": "32"
    }
  },
  "values": [
    "0x0000000000000000000000000000000000000000000000000000000000000001",
    "0x000000000000000000000000000000000000000000000000000000000000002a"
  ]
}
"#]]);
}

#[casttest]
async fn storage_layout_local_immutable(prj: _, cmd: _) {
    prj.add_source(
        "Pinned",
        r#"
contract Pinned {
    address public immutable token;
    uint256 public count;

    constructor(address token_, uint256 count_) {
        token = token_;
        count = count_;
    }
}
"#,
    );

    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let bytecode = cmd
        .forge_fuse()
        .args(["inspect", "Pinned", "bytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let deployment = cmd
        .cast_fuse()
        .args([
            "send",
            "--json",
            "--private-key",
            private_key,
            "--rpc-url",
            &rpc,
            "--create",
            bytecode.trim(),
            "constructor(address,uint256)",
            "0x000000000000000000000000000000000000dEaD",
            "7",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let deployment: serde_json::Value = serde_json::from_str(&deployment).unwrap();
    let address = deployment["contractAddress"].as_str().unwrap();

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["storage", address, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

╭-------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-----------------------╮
| Name  | Type    | Slot | Offset | Bytes | Value | Hex Value                                                          | Contract              |
+==============================================================================================================================================+
| count | uint256 | 0    | 0      | 32    | 7     | 0x0000000000000000000000000000000000000000000000000000000000000007 | src/Pinned.sol:Pinned |
╰-------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-----------------------╯


"#]]);
}

#[casttest]
async fn storage_layout_local_proxy_at_block(prj: _, cmd: _) {
    prj.add_source(
        "Vault",
        r#"
contract Vault {
    address public owner;
    uint256 public totalDeposits;

    function deposit(uint256 amount) external {
        owner = msg.sender;
        totalDeposits += amount;
    }
}
"#,
    );

    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    let clone = sender.create(0).to_string();
    let implementation = sender.create(1).to_string();
    let vault = cmd
        .forge_fuse()
        .args(["inspect", "Vault", "bytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    // A `cast storage` without a build cache writes the one the next run reuses.
    cmd.forge_fuse().arg("clean").assert_success();
    let clone_code = format!(
        "0x3d602d80600a3d3981f3363d3d373d3d3d363d73{}5af43d82803e903d91602b57fd5bf3",
        hex::encode(sender.create(1))
    );

    // Block 1 deploys the clone, block 2 its implementation, and blocks 3 and 4 deposit.
    for args in [
        &["--create", clone_code.as_str()][..],
        &["--create", vault.trim()],
        &[&clone, "deposit(uint256)", "42"],
        &[&clone, "deposit(uint256)", "1"],
    ] {
        cmd.cast_fuse()
            .args(["send", "--private-key", private_key, "--rpc-url", &rpc])
            .args(args)
            .assert_success();
    }

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["storage", &clone, "--proxy", &implementation, "--rpc-url", &rpc, "--block", "1"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Provided proxy address has no deployed code and thus no storage layout

"#]]);

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["storage", &clone, "--proxy", &implementation, "--rpc-url", &rpc, "--block", "3"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

╭---------------+---------+------+--------+-------+---------------------------------------------------+--------------------------------------------------------------------+---------------------╮
| Name          | Type    | Slot | Offset | Bytes | Value                                             | Hex Value                                                          | Contract            |
+================================================================================================================================================================================================+
| owner         | address | 0    | 0      | 20    | 1390849295786071768276380950238675083608645509734 | 0x000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb92266 | src/Vault.sol:Vault |
|---------------+---------+------+--------+-------+---------------------------------------------------+--------------------------------------------------------------------+---------------------|
| totalDeposits | uint256 | 1    | 0      | 32    | 42                                                | 0x000000000000000000000000000000000000000000000000000000000000002a | src/Vault.sol:Vault |
╰---------------+---------+------+--------+-------+---------------------------------------------------+--------------------------------------------------------------------+---------------------╯


"#]]);

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args(["storage", &clone, "--proxy", &implementation, "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

╭---------------+---------+------+--------+-------+---------------------------------------------------+--------------------------------------------------------------------+---------------------╮
| Name          | Type    | Slot | Offset | Bytes | Value                                             | Hex Value                                                          | Contract            |
+================================================================================================================================================================================================+
| owner         | address | 0    | 0      | 20    | 1390849295786071768276380950238675083608645509734 | 0x000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb92266 | src/Vault.sol:Vault |
|---------------+---------+------+--------+-------+---------------------------------------------------+--------------------------------------------------------------------+---------------------|
| totalDeposits | uint256 | 1    | 0      | 32    | 43                                                | 0x000000000000000000000000000000000000000000000000000000000000002b | src/Vault.sol:Vault |
╰---------------+---------+------+--------+-------+---------------------------------------------------+--------------------------------------------------------------------+---------------------╯


"#]]);
}

#[casttest]
async fn storage_root_empty(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    cmd.args([
        "storage-root",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--rpc-url",
        &handle.http_endpoint(),
    ])
    .assert_success()
    .stdout_eq("0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421\n");
}

#[casttest]
async fn implementation_empty(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    cmd.args([
        "implementation",
        "0x0000000000000000000000000000000000000000",
        "--rpc-url",
        &handle.http_endpoint(),
    ])
    .assert_success()
    .stdout_eq("0x0000000000000000000000000000000000000000\n");
}

#[casttest]
async fn admin_empty(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    cmd.args([
        "admin",
        "0x0000000000000000000000000000000000000000",
        "--rpc-url",
        &handle.http_endpoint(),
    ])
    .assert_success()
    .stdout_eq("0x0000000000000000000000000000000000000000\n");
}

#[casttest]
fn index_mapping(cmd: _) {
    cmd.args(["index", "uint256", "42", "6"])
        .assert_success()
        .stdout_eq("0xfc808b0f31a1e6b9cf25ff6289feae9b51017b392cc8e25620a94a38dcdafcc1\n");
    cmd.cast_fuse()
        .args(["index", "string", "hello", "1"])
        .assert_success()
        .stdout_eq("0x8404bb4d805e9ca2bd5dd5c43a107e935c8ec393caa7851b353b3192cd5379ae\n");
    cmd.cast_fuse()
        .args(["index", "address", "0xD0074F4E6490ae3f888d1d4f7E3E43326bD3f0f5", "2"])
        .assert_success()
        .stdout_eq("0x9525a448a9000053a4d151336329d6563b7e80b24f8e628e95527f218e8ab5fb\n");
}

// Implementations with the same contract name looked up through `--proxy` for one address must not
// share cached sources, or the second lookup compiles in the first one's files.
#[casttest]
async fn storage_layout_etherscan_proxy_sources(prj: _, cmd: _) {
    // Random addresses keep the shared Etherscan source cache from leaking between runs.
    let address = Address::random();
    let old_implementation = Address::random();
    let new_implementation = Address::random();
    let metadata = |path: &str, field: &str| {
        let sources = json!({
            path: { "content": format!("pragma solidity ={SOLC_VERSION}; contract Token {{ uint256 {field}; }}") }
        });
        json!({
            "status": "1", "message": "OK", "result": [{
                "SourceCode": sources.to_string(), "ABI": "[]", "ContractName": "Token",
                "CompilerVersion": format!("v{SOLC_VERSION}"), "OptimizationUsed": "0",
                "Runs": "200", "EVMVersion": "Default", "Proxy": "0"
            }]
        })
    };
    // The old implementation's path sorts first, so a shared directory yields its artifact.
    let responses = HashMap::from([
        (old_implementation, metadata("a/Token.sol", "oldValue")),
        (new_implementation, metadata("b/Token.sol", "currentValue")),
    ]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/api",
        get(move |Query(query): Query<HashMap<String, String>>| {
            let response = responses[&query["address"].parse::<Address>().unwrap()].clone();
            async move { Json(response) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fs::write(
        prj.root().join("foundry.toml"),
        format!(
            r#"[profile.default]
etherscan_api_key = "local"
eth_rpc_no_proxy = true

[etherscan]
local = {{ key = "test", url = "{url}/api" }}
"#
        ),
    )
    .unwrap();

    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    for target in [address, old_implementation, new_implementation] {
        api.anvil_set_code(target, Bytes::from_static(&[0x00])).await.unwrap();
    }
    api.anvil_set_storage_at(address, U256::ZERO, B256::with_last_byte(42)).await.unwrap();

    let mut storage = |implementation: Address| {
        cmd.cast_fuse()
            .current_dir(prj.root())
            .args([
                "storage",
                &address.to_string(),
                "--proxy",
                &implementation.to_string(),
                "--rpc-url",
                &rpc,
            ])
            .assert_success()
    };
    storage(old_implementation).stdout_eq(str![[r#"

╭----------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-------------------╮
| Name     | Type    | Slot | Offset | Bytes | Value | Hex Value                                                          | Contract          |
+=============================================================================================================================================+
| oldValue | uint256 | 0    | 0      | 32    | 42    | 0x000000000000000000000000000000000000000000000000000000000000002a | a/Token.sol:Token |
╰----------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-------------------╯


"#]]);
    storage(new_implementation).stdout_eq(str![[r#"

╭--------------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-------------------╮
| Name         | Type    | Slot | Offset | Bytes | Value | Hex Value                                                          | Contract          |
+=================================================================================================================================================+
| currentValue | uint256 | 0    | 0      | 32    | 42    | 0x000000000000000000000000000000000000000000000000000000000000002a | b/Token.sol:Token |
╰--------------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-------------------╯


"#]]);
    server.abort();
}

// Runtime bytecode of a contract with packed and dynamic storage variables.
// Slot 0: address owner (offset 0, width 20), bool paused (offset 20, width 1).
// Slot 1: uint256 total.
// Slot 2: mapping(address => uint256) balances.
// Slot 3: uint256[] values.
// Slot 4: string name.
// Slot 5: uint8 decimals.
const VAULT_RUNTIME: &str = "0x608060405234801561000f575f5ffd5b50600436106100b1575f3560e01c80635c975abb1161006e5780635c975abb146101845780635e383d21146101a75780637a1395aa146101ba5780638da5cb5b146101de578063b6b55f2514610208578063c47f00271461021b575f5ffd5b806306fdde03146100b557806313af4035146100d357806316c38b3c1461010457806327e235e31461012f5780632ddbd13a1461015c578063313ce56714610165575b5f5ffd5b6100bd61022e565b6040516100ca9190610358565b60405180910390f35b6101026100e136600461038d565b5f80546001600160a01b0319166001600160a01b0392909216919091179055565b005b6101026101123660046103ba565b5f8054911515600160a01b0260ff60a01b19909216919091179055565b61014e61013d36600461038d565b60026020525f908152604090205481565b6040519081526020016100ca565b61014e60015481565b6005546101729060ff1681565b60405160ff90911681526020016100ca565b5f5461019790600160a01b900460ff1681565b60405190151581526020016100ca565b61014e6101b53660046103d9565b6102ba565b6101026101c83660046103f0565b6005805460ff191660ff92909216919091179055565b5f546101f0906001600160a01b031681565b6040516001600160a01b0390911681526020016100ca565b6101026102163660046103d9565b6102d9565b610102610229366004610410565b610346565b6004805461023b9061047e565b80601f01602080910402602001604051908101604052809291908181526020018280546102679061047e565b80156102b25780601f10610289576101008083540402835291602001916102b2565b820191905f5260205f20905b81548152906001019060200180831161029557829003601f168201915b505050505081565b600381815481106102c9575f80fd5b5f91825260209091200154905081565b8060015f8282546102ea91906104b6565b9091555050335f908152600260205260408120805483929061030d9084906104b6565b9091555050600380546001810182555f919091527fc2575a0e9e593c00f959f8c92f12db2869c3395a3b0502d05e2516446f71f85b0155565b6004610353828483610545565b505050565b602081525f82518060208401528060208501604085015e5f604082850101526040601f19601f83011684010191505092915050565b5f6020828403121561039d575f5ffd5b81356001600160a01b03811681146103b3575f5ffd5b9392505050565b5f602082840312156103ca575f5ffd5b813580151581146103b3575f5ffd5b5f602082840312156103e9575f5ffd5b5035919050565b5f60208284031215610400575f5ffd5b813560ff811681146103b3575f5ffd5b5f5f60208385031215610421575f5ffd5b823567ffffffffffffffff811115610437575f5ffd5b8301601f81018513610447575f5ffd5b803567ffffffffffffffff81111561045d575f5ffd5b85602082840101111561046e575f5ffd5b6020919091019590945092505050565b600181811c9082168061049257607f821691505b6020821081036104b057634e487b7160e01b5f52602260045260245ffd5b50919050565b808201808211156104d557634e487b7160e01b5f52601160045260245ffd5b92915050565b634e487b7160e01b5f52604160045260245ffd5b601f821115610353578282111561035357805f5260205f20601f840160051c602085101561051a57505f5b90810190601f840160051c035f5b8181101561053d575f83820155600101610528565b505050505050565b67ffffffffffffffff83111561055d5761055d6104db565b6105718361056b835461047e565b836104ef565b5f601f8411600181146105a2575f851561058b5750838201355b5f19600387901b1c1916600186901b1783556105f9565b5f83815260208120601f198716915b828110156105d157868501358255602094850194600190920191016105b1565b50868210156105ed575f1960f88860031b161c19848701351681555b505060018560011b0183555b505050505056fea26469706673582212205a560240f319df50b8f2bb73d006163ccfda98c3cf2207eaee8b5821ce621b6264736f6c63430008260033";

// Runtime bytecode of an EIP-1967 proxy that reads the implementation slot and delegatecalls.
const EIP1967_PROXY_RUNTIME: &str = "0x60806040527f360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc54365f5f375f5f365f845af490503d5f5f3e80603f573d5ffd5b503d5ff3fea264697066735822122016a6e80affed57a5578d246ac5ff5af5b67bff690d5922a0756c552d04a5d7b964736f6c63430008260033";

// Runtime bytecode of an EIP-1967 beacon proxy that calls implementation() on the beacon slot.
const BEACON_PROXY_RUNTIME: &str = "0x60806040527fa3f0ad74e5423aebfd80d3ef4346578335a9a72aeaee59ff6cb3582b35133d5054635c60da1b60e01b6080526020608060046080845afa9050806046575f5ffd5b50608051365f5f375f5f365f845af490503d5f5f3e806063573d5ffd5b503d5ff3fea2646970667358221220520783cf78952b265e2bbfcd0951b2bde44fc163b604f16bffb88d2d9baeb70c64736f6c63430008260033";

const EIP1967_IMPLEMENTATION_SLOT: &str =
    "0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc";
const EIP1967_BEACON_SLOT: &str =
    "0xa3f0ad74e5423aebfd80d3ef4346578335a9a72aeaee59ff6cb3582b35133d50";

fn cast_cmd(cmd: &mut TestCommand) -> &mut TestCommand {
    let cmd = cmd.cast_fuse();
    for var in ["CHAIN", "ETHERSCAN_API_KEY", "FOUNDRY_CONFIG", "FOUNDRY_ETHERSCAN_API_KEY"] {
        cmd.unset_env(var);
    }
    cmd
}

const VAULT_TABLE: &str = r#"
╭------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------╮
| Slot | Offset | Width | Kind      | Value                                                                         | Hex Value                                                          |
+========================================================================================================================================================================================+
| 0x0  | 0      | 20    | scalar    | 1                                                                             | 0x0000000000000000000000000000000000000000000000000000000000000001 |
|------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------|
| 0x0  | 20     | 1     | scalar    | 1                                                                             | 0x0000000000000000000000000000000000000000000000000000000000000001 |
|------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------|
| 0x1  | 0      | 32    | scalar    | 42                                                                            | 0x000000000000000000000000000000000000000000000000000000000000002a |
|------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------|
| 0x2  | 0      | 32    | map       | 0                                                                             | 0x0000000000000000000000000000000000000000000000000000000000000000 |
|------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------|
| 0x3  | 0      | 32    | dyn_array | 2                                                                             | 0x0000000000000000000000000000000000000000000000000000000000000002 |
|------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------|
| 0x4  | 0      | 32    | bytes     | 47226055194461434745431958897357469009552817079588419131632412154350433992708 | 0x6869000000000000000000000000000000000000000000000000000000000004 |
|------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------|
| 0x5  | 0      | 1     | scalar    | 18                                                                            | 0x0000000000000000000000000000000000000000000000000000000000000012 |
╰------+--------+-------+-----------+-------------------------------------------------------------------------------+--------------------------------------------------------------------╯

"#;

#[casttest]
async fn storage_inferred_layout(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let address = Address::with_last_byte(0xaa);
    api.anvil_set_code(address, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    // Slot 0: owner = 0x...01 at offset 0, paused = true at offset 20.
    api.anvil_set_storage_at(
        address,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(address, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(address, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        address,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(address, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    // Without the flag, the existing behavior is unchanged.
    cast_cmd(&mut cmd)
        .args(["storage", &address.to_string(), "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: You must provide an Etherscan API key if you're fetching a remote contract's storage.

"#]]);

    cast_cmd(&mut cmd)
        .args(["storage", &address.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);

    cast_cmd(&mut cmd)
        .args(["storage", &address.to_string(), "--infer-layout", "--json", "--rpc-url", &rpc])
        .assert_json_stdout(str![[r#"
{
  "inferred": true,
  "storage": [
    {
      "slot": "0x0000000000000000000000000000000000000000000000000000000000000000",
      "offset": 0,
      "width": 20,
      "kind": "scalar",
      "value": "0x0000000000000000000000000000000000000000000000000000000000000001"
    },
    {
      "slot": "0x0000000000000000000000000000000000000000000000000000000000000000",
      "offset": 20,
      "width": 1,
      "kind": "scalar",
      "value": "0x0000000000000000000000000000000000000000000000000000000000000001"
    },
    {
      "slot": "0x0000000000000000000000000000000000000000000000000000000000000001",
      "offset": 0,
      "width": 32,
      "kind": "scalar",
      "value": "0x000000000000000000000000000000000000000000000000000000000000002a"
    },
    {
      "slot": "0x0000000000000000000000000000000000000000000000000000000000000002",
      "offset": 0,
      "width": 32,
      "kind": "map",
      "value": "0x0000000000000000000000000000000000000000000000000000000000000000"
    },
    {
      "slot": "0x0000000000000000000000000000000000000000000000000000000000000003",
      "offset": 0,
      "width": 32,
      "kind": "dyn_array",
      "value": "0x0000000000000000000000000000000000000000000000000000000000000002"
    },
    {
      "slot": "0x0000000000000000000000000000000000000000000000000000000000000004",
      "offset": 0,
      "width": 32,
      "kind": "bytes",
      "value": "0x6869000000000000000000000000000000000000000000000000000000000004"
    },
    {
      "slot": "0x0000000000000000000000000000000000000000000000000000000000000005",
      "offset": 0,
      "width": 1,
      "kind": "scalar",
      "value": "0x0000000000000000000000000000000000000000000000000000000000000012"
    }
  ]
}
"#]]);
}

#[casttest]
async fn storage_inferred_layout_proxy(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let proxy = Address::with_last_byte(0xaa);
    let implementation = Address::with_last_byte(0xbb);
    api.anvil_set_code(proxy, Bytes::from_str(EIP1967_PROXY_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_code(implementation, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        proxy,
        U256::from_str(EIP1967_IMPLEMENTATION_SLOT).unwrap(),
        implementation.into_word(),
    )
    .await
    .unwrap();
    // Values live at the proxy address.
    api.anvil_set_storage_at(
        proxy,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(proxy, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(proxy, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        proxy,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(proxy, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &proxy.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Following an EIP-1967 proxy at 0x00000000000000000000000000000000000000AA to its implementation 0x00000000000000000000000000000000000000bb
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);
}

#[casttest]
async fn storage_inferred_layout_unresolved_proxy(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let proxy = Address::with_last_byte(0xaa);
    api.anvil_set_code(proxy, Bytes::from_str(EIP1967_PROXY_RUNTIME).unwrap()).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &proxy.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Contract at 0x00000000000000000000000000000000000000AA looks like an EIP-1967 proxy, but its implementation could not be resolved; cannot infer its storage layout

"#]]);
}

#[casttest]
async fn storage_inferred_layout_minimal_proxy(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let clone = Address::with_last_byte(0xaa);
    let implementation = Address::repeat_byte(0xbb);
    let clone_code = format!(
        "0x363d3d373d3d3d363d73{}5af43d82803e903d91602b57fd5bf3",
        hex::encode(implementation)
    );
    api.anvil_set_code(clone, Bytes::from_str(&clone_code).unwrap()).await.unwrap();
    api.anvil_set_code(implementation, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        clone,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(clone, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(clone, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        clone,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(clone, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &clone.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Following an EIP-1167 minimal proxy at 0x00000000000000000000000000000000000000AA to its implementation 0xbBbBBBBbbBBBbbbBbbBbbbbBBbBbbbbBbBbbBBbB
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);
}

#[casttest]
async fn storage_inferred_layout_beacon_proxy(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let proxy = Address::with_last_byte(0xaa);
    let beacon = Address::with_last_byte(0xbb);
    let implementation = Address::with_last_byte(0xcc);
    api.anvil_set_code(proxy, Bytes::from_str(BEACON_PROXY_RUNTIME).unwrap()).await.unwrap();
    // The beacon returns its implementation address for any call.
    let beacon_code = format!("0x73{}60005260206000f3", hex::encode(implementation));
    api.anvil_set_code(beacon, Bytes::from_str(&beacon_code).unwrap()).await.unwrap();
    api.anvil_set_code(implementation, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        proxy,
        U256::from_str(EIP1967_BEACON_SLOT).unwrap(),
        beacon.into_word(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(
        proxy,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(proxy, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(proxy, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        proxy,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(proxy, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &proxy.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Following an EIP-1967 beacon proxy at 0x00000000000000000000000000000000000000AA to its implementation 0x00000000000000000000000000000000000000cc
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);
}

#[casttest]
async fn storage_inferred_layout_proxy_flag(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let proxy = Address::with_last_byte(0xaa);
    let implementation = Address::with_last_byte(0xbb);
    api.anvil_set_code(proxy, Bytes::from_str(EIP1967_PROXY_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_code(implementation, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        proxy,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(proxy, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(proxy, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        proxy,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(proxy, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    cast_cmd(&mut cmd)
        .args([
            "storage",
            &proxy.to_string(),
            "--proxy",
            &implementation.to_string(),
            "--infer-layout",
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);
}

#[casttest]
async fn storage_inferred_layout_etherscan_unverified(prj: _, cmd: _) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/api",
        get(|| async {
            Json(json!({
                "status": "0",
                "message": "NOTOK",
                "result": "Contract source code not verified"
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fs::write(
        prj.root().join("foundry.toml"),
        format!(
            r#"[profile.default]
etherscan_api_key = "local"
eth_rpc_no_proxy = true

[etherscan]
local = {{ key = "test", url = "{url}/api" }}
"#
        ),
    )
    .unwrap();

    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let address = Address::with_last_byte(0xaa);
    api.anvil_set_code(address, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        address,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(address, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(address, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        address,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(address, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    // Without the flag, the Etherscan error is returned as before.
    cast_cmd(&mut cmd)
        .current_dir(prj.root())
        .args(["storage", &address.to_string(), "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Contract source code not verified: 0x00000000000000000000000000000000000000AA

"#]]);

    cast_cmd(&mut cmd)
        .current_dir(prj.root())
        .args(["storage", &address.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Could not fetch verified source: Contract source code not verified: 0x00000000000000000000000000000000000000AA
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);

    server.abort();
}

#[casttest]
async fn storage_inferred_layout_eip7702(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let account = Address::with_last_byte(0xaa);
    let implementation = Address::with_last_byte(0xbb);
    let delegation = format!("0xef0100{}", hex::encode(implementation));
    api.anvil_set_code(account, Bytes::from_str(&delegation).unwrap()).await.unwrap();
    api.anvil_set_code(implementation, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    // Values live at the delegating account.
    api.anvil_set_storage_at(
        account,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(account, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(account, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        account,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(account, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &account.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Following an EIP-7702 delegation at 0x00000000000000000000000000000000000000AA to its implementation 0x00000000000000000000000000000000000000bb
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);
}

#[casttest]
async fn storage_inferred_layout_proxy_chain(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let clone = Address::with_last_byte(0xaa);
    let proxy = Address::repeat_byte(0x11);
    let implementation = Address::repeat_byte(0x22);
    // An EIP-1167 clone delegates to an EIP-1967 proxy. Delegatecalls keep the
    // clone's storage, so the proxy reads its implementation slot from the clone.
    let clone_code =
        format!("0x363d3d373d3d3d363d73{}5af43d82803e903d91602b57fd5bf3", hex::encode(proxy));
    api.anvil_set_code(clone, Bytes::from_str(&clone_code).unwrap()).await.unwrap();
    api.anvil_set_code(proxy, Bytes::from_str(EIP1967_PROXY_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        clone,
        U256::from_str(EIP1967_IMPLEMENTATION_SLOT).unwrap(),
        implementation.into_word(),
    )
    .await
    .unwrap();
    api.anvil_set_code(implementation, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        clone,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(clone, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(clone, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        clone,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(clone, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &clone.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Following an EIP-1167 minimal proxy at 0x00000000000000000000000000000000000000AA to its implementation 0x1111111111111111111111111111111111111111
Following an EIP-1967 proxy at 0x1111111111111111111111111111111111111111 to its implementation 0x2222222222222222222222222222222222222222
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);

    // With `--proxy`, the implementation slot is still read from the clone's storage.
    cast_cmd(&mut cmd)
        .args([
            "storage",
            &clone.to_string(),
            "--proxy",
            &proxy.to_string(),
            "--infer-layout",
            "--rpc-url",
            &rpc,
        ])
        .assert_success()
        .stderr_eq(str![[r#"
Following an EIP-1967 proxy at 0x1111111111111111111111111111111111111111 to its implementation 0x2222222222222222222222222222222222222222
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);
}

#[casttest]
async fn storage_inferred_layout_max_hops(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let proxies = [
        Address::repeat_byte(0x11),
        Address::repeat_byte(0x22),
        Address::repeat_byte(0x33),
        Address::repeat_byte(0x44),
    ];
    let implementation = Address::repeat_byte(0x55);
    for (i, proxy) in proxies.iter().enumerate() {
        let target = proxies.get(i + 1).copied().unwrap_or(implementation);
        let code =
            format!("0x363d3d373d3d3d363d73{}5af43d82803e903d91602b57fd5bf3", hex::encode(target));
        api.anvil_set_code(*proxy, Bytes::from_str(&code).unwrap()).await.unwrap();
    }
    api.anvil_set_code(implementation, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &proxies[0].to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_failure()
        .stderr_eq(str![[r#"
Following an EIP-1167 minimal proxy at 0x1111111111111111111111111111111111111111 to its implementation 0x2222222222222222222222222222222222222222
Following an EIP-1167 minimal proxy at 0x2222222222222222222222222222222222222222 to its implementation 0x3333333333333333333333333333333333333333
Following an EIP-1167 minimal proxy at 0x3333333333333333333333333333333333333333 to its implementation 0x4444444444444444444444444444444444444444
Error: Contract at 0x4444444444444444444444444444444444444444 is still an EIP-1167 minimal proxy after following 3 proxies; cannot infer its storage layout

"#]]);
}

#[casttest]
async fn storage_inferred_layout_empty(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let address = Address::with_last_byte(0xaa);
    api.anvil_set_code(address, Bytes::from_static(&[0x00])).await.unwrap();

    cast_cmd(&mut cmd)
        .args(["storage", &address.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Storage layout inferred from bytecode; variable names are unavailable.
Warning: No storage variables found in the bytecode.

"#]])
        .stdout_eq("");

    cast_cmd(&mut cmd)
        .args(["storage", &address.to_string(), "--infer-layout", "--json", "--rpc-url", &rpc])
        .assert_json_stdout(str![[r#"
{
  "inferred": true,
  "storage": []
}
"#]]);
}

#[casttest]
async fn storage_inferred_layout_etherscan_verified(prj: _, cmd: _) {
    let address = Address::random();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let sources = json!({
        "Token.sol": { "content": format!("pragma solidity ={SOLC_VERSION}; contract Token {{ uint256 value; }}") }
    });
    let response = json!({
        "status": "1", "message": "OK", "result": [{
            "SourceCode": sources.to_string(), "ABI": "[]", "ContractName": "Token",
            "CompilerVersion": format!("v{SOLC_VERSION}"), "OptimizationUsed": "0",
            "Runs": "200", "EVMVersion": "Default", "Proxy": "0"
        }]
    });
    let app = Router::new().route(
        "/api",
        get(move || {
            let response = response.clone();
            async move { Json(response) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fs::write(
        prj.root().join("foundry.toml"),
        format!(
            r#"[profile.default]
etherscan_api_key = "local"
eth_rpc_no_proxy = true

[etherscan]
local = {{ key = "test", url = "{url}/api" }}
"#
        ),
    )
    .unwrap();

    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    api.anvil_set_code(address, Bytes::from_static(&[0x00])).await.unwrap();
    api.anvil_set_storage_at(address, U256::ZERO, B256::with_last_byte(42)).await.unwrap();

    // A verified layout takes precedence over inference even with the flag.
    cast_cmd(&mut cmd)
        .current_dir(prj.root())
        .args(["storage", &address.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stdout_eq(str![[r#"

╭-------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-----------------╮
| Name  | Type    | Slot | Offset | Bytes | Value | Hex Value                                                          | Contract        |
+========================================================================================================================================+
| value | uint256 | 0    | 0      | 32    | 42    | 0x000000000000000000000000000000000000000000000000000000000000002a | Token.sol:Token |
╰-------+---------+------+--------+-------+-------+--------------------------------------------------------------------+-----------------╯


"#]]);

    server.abort();
}

#[casttest]
async fn storage_inferred_layout_unsupported_explorer_chain(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let address = Address::with_last_byte(0xaa);
    api.anvil_set_code(address, Bytes::from_str(VAULT_RUNTIME).unwrap()).await.unwrap();
    api.anvil_set_storage_at(
        address,
        U256::ZERO,
        B256::from_str("0x0000000000000000000000010000000000000000000000000000000000000001")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(address, U256::from(1), B256::with_last_byte(42)).await.unwrap();
    api.anvil_set_storage_at(address, U256::from(3), B256::with_last_byte(2)).await.unwrap();
    api.anvil_set_storage_at(
        address,
        U256::from(4),
        B256::from_str("0x6869000000000000000000000000000000000000000000000000000000000004")
            .unwrap(),
    )
    .await
    .unwrap();
    api.anvil_set_storage_at(address, U256::from(5), B256::with_last_byte(18)).await.unwrap();

    // Anvil's chain id has no Etherscan deployment: an unrelated ETHERSCAN_API_KEY
    // must not block bytecode inference.
    let cmd = cast_cmd(&mut cmd);
    cmd.env("ETHERSCAN_API_KEY", "test");
    cmd.args(["storage", &address.to_string(), "--infer-layout", "--rpc-url", &rpc])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Could not initialize explorer client: Chain anvil-hardhat not supported
Warning: Storage layout inferred from bytecode; variable names are unavailable.

"#]])
        .stdout_eq(VAULT_TABLE);
}
