//! On-disk caching of fork state under `rpc_storage_caching`.

use alloy_primitives::{B256, U256, address};
use anvil::{NodeConfig, spawn};
use foundry_config::{
    Config,
    cache::{CachedChains, CachedEndpoints, StorageCachingConfig},
};
use foundry_test_utils::str;

#[forgetest]
async fn fork_cache_path_is_resolved_against_project_root(prj: _, cmd: _) {
    // Development chain IDs are never cached, and a random one keeps the default cache unused.
    let chain_id = u64::from_be_bytes(B256::random()[..8].try_into().unwrap());
    let (api, anvil) = spawn(NodeConfig::test().with_chain_id(Some(chain_id))).await;
    api.anvil_set_balance(address!("0x0000000000000000000000000000000000001234"), U256::from(42))
        .await
        .unwrap();
    api.mine_one().await.unwrap();

    prj.update_config(|config| {
        config.rpc_storage_caching = StorageCachingConfig {
            chains: CachedChains::All,
            endpoints: CachedEndpoints::All,
            path: Some("fork-cache".into()),
        };
    });
    prj.add_test(
        "ForkCache.t.sol",
        r#"
interface Vm {
    function envString(string calldata) external returns (string memory);
    function createSelectFork(string calldata, uint256) external returns (uint256);
}

contract ForkCacheTest {
    Vm constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);

    function test_fork() public {
        vm.createSelectFork(vm.envString("FORK_CACHE_RPC_URL"), 1);
        require(address(0x1234).balance == 42, "balance");
    }
}
"#,
    );

    // Run from a subdirectory so that a path resolved against the working directory differs.
    let subdir = prj.root().join("test");
    cmd.current_dir(&subdir).env("FORK_CACHE_RPC_URL", anvil.http_endpoint());
    cmd.arg("test").root_arg().assert_success().stderr_eq(str![""]);

    // The cache of a block is a folder named after it, with one file per endpoint.
    let block_dir = prj.root().join("fork-cache").join(chain_id.to_string()).join("1");
    let cache_files = || {
        let mut files = std::fs::read_dir(&block_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        files.sort();
        files
    };
    let first = cache_files();
    assert_eq!(first.len(), 1);
    assert!(!subdir.join("fork-cache").exists());
    assert!(!Config::foundry_block_cache_dir(chain_id, 1).unwrap().exists());

    // Another URL of the same node keeps its own file, and leaves the first one intact.
    let cached = std::fs::read(&first[0]).unwrap();
    let other_url = format!("{}/", anvil.http_endpoint());
    cmd.forge_fuse().current_dir(&subdir).env("FORK_CACHE_RPC_URL", other_url);
    cmd.arg("test").root_arg().assert_success().stderr_eq(str![""]);
    assert_eq!(cache_files().len(), 2);
    assert!(cache_files().contains(&first[0]));
    assert_eq!(std::fs::read(&first[0]).unwrap(), cached);
}
