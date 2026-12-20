//! Explorer source lookup tests.

use alloy_primitives::{Address, map::HashMap};
use axum::{Json, Router, extract::Query, routing::get};
use foundry_block_explorers::{Client, contract::ContractMetadata};
use foundry_common::abi::find_source;
use serde_json::json;

const PROXY: Address = Address::repeat_byte(0x11);
const IMPLEMENTATION: Address = Address::repeat_byte(0x22);

/// Looks up the source of [`PROXY`] on a mock explorer that reports it as a proxy of
/// [`IMPLEMENTATION`], which is verified if `implementation_verified` is set.
async fn find_proxy_source(implementation_verified: bool) -> (Address, ContractMetadata) {
    let app = Router::new().route(
        "/api",
        get(move |Query(query): Query<HashMap<String, String>>| async move {
            let verified = |name: &str, proxy: &str| {
                json!({
                    "status": "1",
                    "message": "OK",
                    "result": [{
                        "SourceCode": format!("contract {name} {{}}"),
                        "ABI": "[]",
                        "ContractName": name,
                        "CompilerVersion": "v0.8.30+commit.73712a01",
                        "OptimizationUsed": "0",
                        "EVMVersion": "Default",
                        "Proxy": proxy,
                        "Implementation": IMPLEMENTATION
                    }]
                })
            };
            Json(if query["address"] == PROXY.to_string() {
                verified("Proxy", "1")
            } else if implementation_verified {
                verified("Implementation", "0")
            } else {
                json!({
                    "status": "0",
                    "message": "NOTOK",
                    "result": "Contract source code not verified"
                })
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::builder()
        .with_api_url(&url)
        .unwrap()
        .with_url(&url)
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    let result = find_source(client, PROXY).await;
    server.abort();
    result.unwrap()
}

#[tokio::test]
async fn follows_proxy_to_verified_implementation() {
    let (address, source) = find_proxy_source(true).await;
    assert_eq!(address, IMPLEMENTATION);
    assert_eq!(source.items[0].contract_name, "Implementation");
}

#[tokio::test]
async fn falls_back_to_proxy_source_for_unverified_implementation() {
    let (address, source) = find_proxy_source(false).await;
    assert_eq!(address, PROXY);
    assert_eq!(source.items[0].contract_name, "Proxy");
}
