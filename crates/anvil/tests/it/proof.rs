//! tests for `eth_getProof`

use alloy_consensus::{EMPTY_ROOT_HASH, TrieAccount, constants::KECCAK_EMPTY};
use alloy_network::ReceiptResponse;
use alloy_primitives::{Address, B256, Bytes, U256, address, bytes, fixed_bytes, keccak256};
use alloy_provider::Provider;
use alloy_rpc_types::{
    BlockId, EIP1186AccountProofResponse, EIP1186StorageProof, TransactionRequest,
    serde_helpers::JsonStorageKey,
};
use alloy_serde::WithOtherFields;
use alloy_trie::{Nibbles, proof::verify_proof};
use anvil::{
    NodeConfig,
    eth::{EthApi, error::BlockchainError},
    spawn,
};
use axum::{Json, Router, routing::post};
use foundry_evm_hardforks::EthereumHardfork;
use foundry_primitives::FoundryNetwork;
use serde_json::Value;
use std::{collections::BTreeMap, str::FromStr};

async fn verify_account_proof(
    api: &EthApi<FoundryNetwork>,
    address: Address,
    proof: impl IntoIterator<Item = &str>,
) {
    let expected_proof =
        proof.into_iter().map(Bytes::from_str).collect::<Result<Vec<_>, _>>().unwrap();
    let proof = api.get_proof(address, Vec::new(), None).await.unwrap();

    assert_eq!(proof.account_proof, expected_proof);
}

async fn verify_storage_proof(
    api: &EthApi<FoundryNetwork>,
    address: Address,
    slot: B256,
    proof: impl IntoIterator<Item = &str>,
) {
    let expected_proof =
        proof.into_iter().map(Bytes::from_str).collect::<Result<Vec<_>, _>>().unwrap();
    let proof = api.get_proof(address, vec![slot.into()], None).await.unwrap();

    assert_eq!(proof.storage_proof[0].proof, expected_proof);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_account_proof() {
    let (api, _handle) = spawn(NodeConfig::empty_state()).await;

    api.anvil_set_balance(
        address!("0x2031f89b3ea8014eb51a78c316e42af3e0d7695f"),
        U256::from(45000000000000000000_u128),
    )
    .await
    .unwrap();
    api.anvil_set_balance(address!("0x33f0fc440b8477fcfbe9d0bf8649e7dea9baedb2"), U256::ONE)
        .await
        .unwrap();
    api.anvil_set_balance(
        address!("0x62b0dd4aab2b1a0a04e279e2b828791a10755528"),
        U256::from(1100000000000000000_u128),
    )
    .await
    .unwrap();
    api.anvil_set_balance(
        address!("0x1ed9b1dd266b607ee278726d324b855a093394a6"),
        U256::from(120000000000000000_u128),
    )
    .await
    .unwrap();

    // Note: proof values account for canonical system contracts deployed at genesis.
    verify_account_proof(&api, address!("0x2031f89b3ea8014eb51a78c316e42af3e0d7695f"), [
        "0xf8b1a01b364e3129f37e246c67cc9057c2dbb2a2bb7121fbab3d4ba5594bd669bb0e948080a0d4d73c7f221617e0bfb2d26079b1c2011f3670e79cf1cb67042ee1f20055c79a8080a0347892f3eeb6af4d4574ad0b89706247951bbbece83ef27efc46eb96436598b5808080a07e35bed15a14b4072a0929310da6a26e34d7017a82cca3589d7d0badb53de2e38080a0790246e443226568e8e28a7a70e77c5054bb012bdf72e505ee44786476232a47808080",
        "0xe217a040f916999be583c572cc4dd369ec53b0a99f7de95f13880cf203d98f935ed1b3",
        "0xf87180a04fb9bab4bb88c062f32452b7c94c8f64d07b5851d44a39f1e32ba4b1829fdbfb8080808080a0b61eeb2eb82808b73c4ad14140a2836689f4ab8445d69dd40554eaf1fce34bc080808080808080a0dea230ff2026e65de419288183a340125b04b8405cc61627b3b4137e2260a1e880",
        "0xf8719f31355ec1c8f7e26bb3ccbcb0b75d870d15846c0b98e5cc452db46c37faea40b84ff84d80890270801d946c940000a056e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421a0c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
    ]).await;

    verify_account_proof(&api, address!("0x33f0fc440b8477fcfbe9d0bf8649e7dea9baedb2"), [
        "0xf8b1a01b364e3129f37e246c67cc9057c2dbb2a2bb7121fbab3d4ba5594bd669bb0e948080a0d4d73c7f221617e0bfb2d26079b1c2011f3670e79cf1cb67042ee1f20055c79a8080a0347892f3eeb6af4d4574ad0b89706247951bbbece83ef27efc46eb96436598b5808080a07e35bed15a14b4072a0929310da6a26e34d7017a82cca3589d7d0badb53de2e38080a0790246e443226568e8e28a7a70e77c5054bb012bdf72e505ee44786476232a47808080",
        "0xe217a040f916999be583c572cc4dd369ec53b0a99f7de95f13880cf203d98f935ed1b3",
        "0xf87180a04fb9bab4bb88c062f32452b7c94c8f64d07b5851d44a39f1e32ba4b1829fdbfb8080808080a0b61eeb2eb82808b73c4ad14140a2836689f4ab8445d69dd40554eaf1fce34bc080808080808080a0dea230ff2026e65de419288183a340125b04b8405cc61627b3b4137e2260a1e880",
        "0xe48200d3a0ef957210bca5b9b402d614eb8408c88cfbf4913eb6ab83ca233c8b8f0e626b54",
        "0xf851808080a02743a5addaf4cf9b8c0c073e1eaa555deaaf8c41cb2b41958e88624fa45c2d908080808080a0bfbf6937911dfb88113fecdaa6bde822e4e99dae62489fcf61a91cb2f36793d680808080808080",
        "0xf8679e207781e762f3577784bab7491fcc43e291ce5a356b9bc517ac52eed3a37ab846f8448001a056e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421a0c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
    ]).await;

    verify_account_proof(&api, address!("0x62b0dd4aab2b1a0a04e279e2b828791a10755528"), [
        "0xf8b1a01b364e3129f37e246c67cc9057c2dbb2a2bb7121fbab3d4ba5594bd669bb0e948080a0d4d73c7f221617e0bfb2d26079b1c2011f3670e79cf1cb67042ee1f20055c79a8080a0347892f3eeb6af4d4574ad0b89706247951bbbece83ef27efc46eb96436598b5808080a07e35bed15a14b4072a0929310da6a26e34d7017a82cca3589d7d0badb53de2e38080a0790246e443226568e8e28a7a70e77c5054bb012bdf72e505ee44786476232a47808080",
        "0xe217a040f916999be583c572cc4dd369ec53b0a99f7de95f13880cf203d98f935ed1b3",
        "0xf87180a04fb9bab4bb88c062f32452b7c94c8f64d07b5851d44a39f1e32ba4b1829fdbfb8080808080a0b61eeb2eb82808b73c4ad14140a2836689f4ab8445d69dd40554eaf1fce34bc080808080808080a0dea230ff2026e65de419288183a340125b04b8405cc61627b3b4137e2260a1e880",
        "0xf8709f3936599f93b769acf90c7178fd2ddcac1b5b4bc9949ee5a04b7e0823c2446eb84ef84c80880f43fc2c04ee0000a056e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421a0c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
    ]).await;

    verify_account_proof(&api, address!("0x1ed9b1dd266b607ee278726d324b855a093394a6"), [
        "0xf8b1a01b364e3129f37e246c67cc9057c2dbb2a2bb7121fbab3d4ba5594bd669bb0e948080a0d4d73c7f221617e0bfb2d26079b1c2011f3670e79cf1cb67042ee1f20055c79a8080a0347892f3eeb6af4d4574ad0b89706247951bbbece83ef27efc46eb96436598b5808080a07e35bed15a14b4072a0929310da6a26e34d7017a82cca3589d7d0badb53de2e38080a0790246e443226568e8e28a7a70e77c5054bb012bdf72e505ee44786476232a47808080",
        "0xe217a040f916999be583c572cc4dd369ec53b0a99f7de95f13880cf203d98f935ed1b3",
        "0xf87180a04fb9bab4bb88c062f32452b7c94c8f64d07b5851d44a39f1e32ba4b1829fdbfb8080808080a0b61eeb2eb82808b73c4ad14140a2836689f4ab8445d69dd40554eaf1fce34bc080808080808080a0dea230ff2026e65de419288183a340125b04b8405cc61627b3b4137e2260a1e880",
        "0xe48200d3a0ef957210bca5b9b402d614eb8408c88cfbf4913eb6ab83ca233c8b8f0e626b54",
        "0xf851808080a02743a5addaf4cf9b8c0c073e1eaa555deaaf8c41cb2b41958e88624fa45c2d908080808080a0bfbf6937911dfb88113fecdaa6bde822e4e99dae62489fcf61a91cb2f36793d680808080808080",
        "0xf86f9e207a32b8ab5eb4b043c65b1f00c93f517bc8883c5cd31baf8e8a279475e3b84ef84c808801aa535d3d0c0000a056e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421a0c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
    ]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_storage_proof() {
    let target = address!("0x1ed9b1dd266b607ee278726d324b855a093394a6");

    let (api, _handle) = spawn(NodeConfig::empty_state()).await;
    let storage: BTreeMap<U256, B256> =
        serde_json::from_str(include_str!("../../test-data/storage_sample.json")).unwrap();

    for (key, value) in storage {
        api.anvil_set_storage_at(target, key, value).await.unwrap();
    }

    verify_storage_proof(&api, target, fixed_bytes!("0000000000000000000000000000000000000000000000000000000000000022"), [
        "0xf9019180a0aafd5b14a6edacd149e110ba6776a654f2dbffca340902be933d011113f2750380a0a502c93b1918c4c6534d4593ae03a5a23fa10ebc30ffb7080b297bff2446e42da02eb2bf45fd443bd1df8b6f9c09726a4c6252a0f7896a131a081e39a7f644b38980a0a9cf7f673a0bce76fd40332afe8601542910b48dea44e93933a3e5e930da5d19a0ddf79db0a36d0c8134ba143bcb541cd4795a9a2bae8aca0ba24b8d8963c2a77da0b973ec0f48f710bf79f63688485755cbe87f9d4c68326bb83c26af620802a80ea0f0855349af6bf84afc8bca2eda31c8ef8c5139be1929eeb3da4ba6b68a818cb0a0c271e189aeeb1db5d59d7fe87d7d6327bbe7cfa389619016459196497de3ccdea0e7503ba5799e77aa31bbe1310c312ca17b2c5bcc8fa38f266675e8f154c2516ba09278b846696d37213ab9d20a5eb42b03db3173ce490a2ef3b2f3b3600579fc63a0e9041059114f9c910adeca12dbba1fef79b2e2c8899f2d7213cd22dfe4310561a047c59da56bb2bf348c9dd2a2e8f5538a92b904b661cfe54a4298b85868bbe4858080",
        "0xf85180a0776aa456ba9c5008e03b82b841a9cf2fc1e8578cfacd5c9015804eae315f17fb80808080808080808080808080a072e3e284d47badbb0a5ca1421e1179d3ea90cc10785b26b74fb8a81f0f9e841880",
        "0xf843a020035b26e3e9eee00e0d72fd1ee8ddca6894550dca6916ea2ac6baa90d11e510a1a0f5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb4b"
    ]).await;

    verify_storage_proof(&api, target, fixed_bytes!("0000000000000000000000000000000000000000000000000000000000000023"), [
        "0xf9019180a0aafd5b14a6edacd149e110ba6776a654f2dbffca340902be933d011113f2750380a0a502c93b1918c4c6534d4593ae03a5a23fa10ebc30ffb7080b297bff2446e42da02eb2bf45fd443bd1df8b6f9c09726a4c6252a0f7896a131a081e39a7f644b38980a0a9cf7f673a0bce76fd40332afe8601542910b48dea44e93933a3e5e930da5d19a0ddf79db0a36d0c8134ba143bcb541cd4795a9a2bae8aca0ba24b8d8963c2a77da0b973ec0f48f710bf79f63688485755cbe87f9d4c68326bb83c26af620802a80ea0f0855349af6bf84afc8bca2eda31c8ef8c5139be1929eeb3da4ba6b68a818cb0a0c271e189aeeb1db5d59d7fe87d7d6327bbe7cfa389619016459196497de3ccdea0e7503ba5799e77aa31bbe1310c312ca17b2c5bcc8fa38f266675e8f154c2516ba09278b846696d37213ab9d20a5eb42b03db3173ce490a2ef3b2f3b3600579fc63a0e9041059114f9c910adeca12dbba1fef79b2e2c8899f2d7213cd22dfe4310561a047c59da56bb2bf348c9dd2a2e8f5538a92b904b661cfe54a4298b85868bbe4858080",
        "0xf8518080808080a0d546c4ca227a267d29796643032422374624ed109b3d94848c5dc06baceaee76808080808080a027c48e210ccc6e01686be2d4a199d35f0e1e8df624a8d3a17c163be8861acd6680808080",
        "0xf843a0207b2b5166478fd4318d2acc6cc2c704584312bdd8781b32d5d06abda57f4230a1a0db56114e00fdd4c1f85c892bf35ac9a89289aaecb1ebd0a96cde606a748b5d71"
    ]).await;

    verify_storage_proof(&api, target, fixed_bytes!("0000000000000000000000000000000000000000000000000000000000000024"), [
        "0xf9019180a0aafd5b14a6edacd149e110ba6776a654f2dbffca340902be933d011113f2750380a0a502c93b1918c4c6534d4593ae03a5a23fa10ebc30ffb7080b297bff2446e42da02eb2bf45fd443bd1df8b6f9c09726a4c6252a0f7896a131a081e39a7f644b38980a0a9cf7f673a0bce76fd40332afe8601542910b48dea44e93933a3e5e930da5d19a0ddf79db0a36d0c8134ba143bcb541cd4795a9a2bae8aca0ba24b8d8963c2a77da0b973ec0f48f710bf79f63688485755cbe87f9d4c68326bb83c26af620802a80ea0f0855349af6bf84afc8bca2eda31c8ef8c5139be1929eeb3da4ba6b68a818cb0a0c271e189aeeb1db5d59d7fe87d7d6327bbe7cfa389619016459196497de3ccdea0e7503ba5799e77aa31bbe1310c312ca17b2c5bcc8fa38f266675e8f154c2516ba09278b846696d37213ab9d20a5eb42b03db3173ce490a2ef3b2f3b3600579fc63a0e9041059114f9c910adeca12dbba1fef79b2e2c8899f2d7213cd22dfe4310561a047c59da56bb2bf348c9dd2a2e8f5538a92b904b661cfe54a4298b85868bbe4858080",
        "0xf85180808080a030263404acfee103d0b1019053ff3240fce433c69b709831673285fa5887ce4c80808080808080a0f8f1fbb1f7b482d9860480feebb83ff54a8b6ec1ead61cc7d2f25d7c01659f9c80808080",
        "0xf843a020d332d19b93bcabe3cce7ca0c18a052f57e5fd03b4758a09f30f5ddc4b22ec4a1a0c78009fdf07fc56a11f122370658a353aaa542ed63e44c4bc15ff4cd105ab33c",
    ]).await;

    verify_storage_proof(&api, target, fixed_bytes!("0000000000000000000000000000000000000000000000000000000000000100"), [
        "0xf9019180a0aafd5b14a6edacd149e110ba6776a654f2dbffca340902be933d011113f2750380a0a502c93b1918c4c6534d4593ae03a5a23fa10ebc30ffb7080b297bff2446e42da02eb2bf45fd443bd1df8b6f9c09726a4c6252a0f7896a131a081e39a7f644b38980a0a9cf7f673a0bce76fd40332afe8601542910b48dea44e93933a3e5e930da5d19a0ddf79db0a36d0c8134ba143bcb541cd4795a9a2bae8aca0ba24b8d8963c2a77da0b973ec0f48f710bf79f63688485755cbe87f9d4c68326bb83c26af620802a80ea0f0855349af6bf84afc8bca2eda31c8ef8c5139be1929eeb3da4ba6b68a818cb0a0c271e189aeeb1db5d59d7fe87d7d6327bbe7cfa389619016459196497de3ccdea0e7503ba5799e77aa31bbe1310c312ca17b2c5bcc8fa38f266675e8f154c2516ba09278b846696d37213ab9d20a5eb42b03db3173ce490a2ef3b2f3b3600579fc63a0e9041059114f9c910adeca12dbba1fef79b2e2c8899f2d7213cd22dfe4310561a047c59da56bb2bf348c9dd2a2e8f5538a92b904b661cfe54a4298b85868bbe4858080",
        "0xf891a090bacef44b189ddffdc5f22edc70fe298c58e5e523e6e1dfdf7dbc6d657f7d1b80a026eed68746028bc369eb456b7d3ee475aa16f34e5eaa0c98fdedb9c59ebc53b0808080a09ce86197173e14e0633db84ce8eea32c5454eebe954779255644b45b717e8841808080a0328c7afb2c58ef3f8c4117a8ebd336f1a61d24591067ed9c5aae94796cac987d808080808080",
    ]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_random_account_proofs() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    for acc in std::iter::repeat_with(Address::random).take(10) {
        let _ = api
            .get_proof(acc, Vec::new(), None)
            .await
            .unwrap_or_else(|_| panic!("Failed to get proof for {acc:?}"));
    }
}

// An account that is not in the state has zero hashes and empty storage proofs.
#[tokio::test(flavor = "multi_thread")]
async fn test_missing_account_proof() {
    // Shanghai still deletes accounts on `SELFDESTRUCT`.
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Shanghai.into()))).await;
    let provider = handle.http_provider();

    // `SELFDESTRUCT(CALLER)` deletes the account and its storage.
    let deleted = Address::random();
    api.anvil_set_code(deleted, bytes!("33ff")).await.unwrap();
    api.anvil_set_storage_at(deleted, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
    let tx = TransactionRequest::default().from(handle.dev_accounts().next().unwrap()).to(deleted);
    let receipt = provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
    let state_root = provider.get_block(receipt.block_number.unwrap().into()).await.unwrap();
    let state_root = state_root.unwrap().header.state_root;

    for address in [deleted, Address::random()] {
        let proof = api.get_proof(address, vec![B256::ZERO.into()], None).await.unwrap();
        verify_proof(state_root, Nibbles::unpack(keccak256(address)), None, &proof.account_proof)
            .unwrap();
        assert_eq!(
            proof,
            EIP1186AccountProofResponse {
                address,
                account_proof: proof.account_proof.clone(),
                storage_proof: vec![EIP1186StorageProof {
                    key: JsonStorageKey::Hash(B256::ZERO),
                    value: U256::ZERO,
                    proof: vec![],
                }],
                ..Default::default()
            }
        );
    }

    // An existing account with no code, balance or storage keeps its own hashes.
    let empty = Address::random();
    api.anvil_set_nonce(empty, U256::ONE).await.unwrap();
    let proof = api.get_proof(empty, vec![B256::ZERO.into()], None).await.unwrap();
    assert_eq!(proof.nonce, 1);
    assert_eq!(proof.code_hash, KECCAK_EMPTY);
    assert_eq!(proof.storage_hash, EMPTY_ROOT_HASH);
}

// Accounts that the pending block does not touch keep their head state.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_pending_proof() {
    // Shanghai runs no system calls, so an empty pending block does not change the state.
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Shanghai.into()))).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();
    let mut accounts = handle.dev_accounts();
    let (sender, untouched) = (accounts.next().unwrap(), accounts.next().unwrap());

    let latest = provider.get_proof(untouched, vec![B256::ZERO]).await.unwrap();
    assert_eq!(provider.get_proof(untouched, vec![B256::ZERO]).pending().await.unwrap(), latest);

    let recipient = Address::random();
    let tx = TransactionRequest::default().from(sender).to(recipient).value(U256::from(100));
    let _ = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();

    let pending_root =
        provider.get_block(BlockId::pending()).await.unwrap().unwrap().header.state_root;
    for (address, balance) in [(untouched, latest.balance), (recipient, U256::from(100))] {
        let proof = provider.get_proof(address, vec![]).pending().await.unwrap();
        assert_eq!(proof.balance, balance);
        assert_eq!(keccak256(&proof.account_proof[0]), pending_root);
    }
}

// Storage keys can be quantities and are returned in the form they were requested.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_proof_with_quantity_keys() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let address = Address::random();
    api.anvil_set_balance(address, U256::ONE).await.unwrap();
    api.anvil_set_storage_at(address, U256::ONE, B256::with_last_byte(7)).await.unwrap();

    let hash = B256::with_last_byte(1);
    let proof: EIP1186AccountProofResponse = provider
        .raw_request("eth_getProof".into(), (address, ("0x1", hash), "latest"))
        .await
        .unwrap();
    let [quantity, full] = &proof.storage_proof[..] else { panic!("{proof:?}") };
    assert_eq!(quantity.key, JsonStorageKey::Number(U256::ONE));
    assert_eq!(full.key, JsonStorageKey::Hash(hash));
    assert_eq!(quantity.value, U256::from(7));
    assert_eq!((&quantity.value, &quantity.proof), (&full.value, &full.proof));

    // Keys must be hex strings, so a JSON number is invalid.
    let err = provider
        .raw_request::<_, EIP1186AccountProofResponse>(
            "eth_getProof".into(),
            (address, [1], "latest"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.as_error_resp().unwrap().code, -32602);
}

// A fork upstream can return one proof per distinct slot, which each requested key reuses.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_proof_from_deduplicating_fork() {
    let (origin_api, origin_handle) = spawn(NodeConfig::test()).await;
    let address = Address::random();
    origin_api.anvil_set_storage_at(address, U256::ONE, B256::with_last_byte(7)).await.unwrap();
    origin_api.anvil_set_storage_at(address, U256::from(2), B256::with_last_byte(9)).await.unwrap();

    // Forward requests to the origin, deduplicating storage keys like Nethermind does.
    let origin = origin_handle.http_endpoint();
    let client = reqwest::Client::new();
    let router = Router::new().route(
        "/",
        post(move |Json(mut request): Json<Value>| {
            let origin = origin.clone();
            let client = client.clone();
            async move {
                if request["method"] == "eth_getProof" {
                    let keys = request["params"][1].as_array().unwrap();
                    let mut unique = Vec::new();
                    for key in keys {
                        if !unique.contains(key) {
                            unique.push(key.clone());
                        }
                    }
                    request["params"][1] = unique.into();
                }
                let response = client.post(origin).json(&request).send().await.unwrap();
                Json(response.json::<Value>().await.unwrap())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let proxy = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (_api, handle) = spawn(NodeConfig::test().with_eth_rpc_url(Some(endpoint))).await;
    // Slot 1 is requested as a quantity and as a hash, which the upstream sees as one key.
    let slot = B256::with_last_byte(1);
    let proof: EIP1186AccountProofResponse = handle
        .http_provider()
        .raw_request("eth_getProof".into(), (address, ("0x1", slot, "0x2"), "latest"))
        .await
        .unwrap();
    let pairs =
        proof.storage_proof.iter().map(|proof| (proof.key, proof.value)).collect::<Vec<_>>();
    assert_eq!(
        pairs,
        [
            (JsonStorageKey::Number(U256::ONE), U256::from(7)),
            (JsonStorageKey::Hash(slot), U256::from(7)),
            (JsonStorageKey::Number(U256::from(2)), U256::from(9)),
        ]
    );
    proxy.abort();
}

// The fork block is proven by the fork, matching its header, also without a local snapshot. Later
// blocks prove unchanged accounts at the fork block, and locally changed ones only if their storage
// is fully known.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_proof_on_fork() {
    let (origin_api, origin_handle) = spawn(NodeConfig::test()).await;
    let address = Address::random();
    origin_api.anvil_set_code(address, bytes!("0x00")).await.unwrap();
    origin_api.anvil_set_balance(address, U256::from(42)).await.unwrap();
    origin_api.anvil_set_storage_at(address, U256::ZERO, B256::with_last_byte(7)).await.unwrap();
    let dev = origin_handle.dev_accounts().next().unwrap();
    origin_api.anvil_set_balance(dev, U256::ONE).await.unwrap();
    origin_api.evm_mine(None).await.unwrap();
    let slot = vec![JsonStorageKey::Number(U256::ZERO)];
    let expected = origin_api.get_proof(address, slot.clone(), None).await.unwrap();

    let config = NodeConfig::test()
        .with_eth_rpc_url(Some(origin_handle.http_endpoint()))
        .set_pruned_history(Some(None));
    let (api, _handle) = spawn(config).await;
    let fork_number = api.block_number().unwrap().to::<u64>();
    let state_root =
        api.block_by_number(fork_number.into()).await.unwrap().unwrap().header.state_root;
    api.evm_mine(None).await.unwrap();

    // The fork funds its dev accounts locally, which the fork block's header does not include.
    for (account, balance) in [(address, U256::from(42)), (dev, U256::ONE)] {
        let proof = api.get_proof(account, Vec::new(), Some(fork_number.into())).await.unwrap();
        assert_eq!(proof.balance, balance);
        let trie_account =
            TrieAccount::new(proof.nonce, proof.balance, proof.storage_hash, proof.code_hash);
        let leaf = Some(alloy_rlp::encode(trie_account));
        verify_proof(state_root, Nibbles::unpack(keccak256(account)), leaf, &proof.account_proof)
            .unwrap();
    }

    let proof = api.get_proof(address, slot.clone(), None).await.unwrap();
    assert_eq!(
        (proof.balance, proof.nonce, proof.code_hash, proof.storage_hash),
        (expected.balance, expected.nonce, expected.code_hash, expected.storage_hash)
    );
    assert_eq!(proof.storage_proof[0].value, U256::from(7));

    // Only the balance is known locally, not the storage.
    api.anvil_set_balance(address, U256::ONE).await.unwrap();
    let err = api.get_proof(address, slot, None).await.unwrap_err();
    assert!(matches!(err, BlockchainError::DataUnavailable), "{err:?}");
}
