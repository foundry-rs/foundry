use alloy_consensus::{Blob, BlobTransactionSidecar, Bytes48};
use alloy_network::{Ethereum, EthereumWallet};
use alloy_primitives::Bytes;
use alloy_provider::{
    Identity, RootProvider, builder,
    fillers::{ChainIdFiller, FillProvider, GasFiller, JoinFill, NonceFiller, WalletFiller},
};
use foundry_common::provider::{
    ProviderBuilder, RetryProvider, RetryProviderWithSigner, get_http_provider,
};

pub fn http_provider(http_endpoint: &str) -> RetryProvider {
    get_http_provider(http_endpoint)
}

pub fn http_provider_with_signer(
    http_endpoint: &str,
    signer: EthereumWallet,
) -> RetryProviderWithSigner {
    ProviderBuilder::new(http_endpoint)
        .build_with_wallet(signer)
        .expect("failed to build Alloy HTTP provider with signer")
}

pub fn ws_provider_with_signer(
    ws_endpoint: &str,
    signer: EthereumWallet,
) -> RetryProviderWithSigner {
    ProviderBuilder::new(ws_endpoint)
        .build_with_wallet(signer)
        .expect("failed to build Alloy WS provider with signer")
}

/// Currently required to get around <https://github.com/alloy-rs/alloy/issues/296>
pub async fn connect_pubsub(conn_str: &str) -> RootProvider {
    builder().connect(conn_str).await.unwrap()
}

type PubsubSigner = FillProvider<
    JoinFill<
        JoinFill<
            Identity,
            JoinFill<
                GasFiller,
                JoinFill<
                    alloy_provider::fillers::BlobGasFiller,
                    JoinFill<NonceFiller, ChainIdFiller>,
                >,
            >,
        >,
        WalletFiller<EthereumWallet>,
    >,
    RootProvider,
    Ethereum,
>;

pub async fn connect_pubsub_with_wallet(conn_str: &str, wallet: EthereumWallet) -> PubsubSigner {
    alloy_provider::ProviderBuilder::new().wallet(wallet).connect(conn_str).await.unwrap()
}

pub async fn ipc_provider_with_wallet(
    ipc_endpoint: &str,
    wallet: EthereumWallet,
) -> RetryProviderWithSigner {
    ProviderBuilder::new(ipc_endpoint)
        .build_with_wallet(wallet)
        .expect("failed to build Alloy IPC provider with signer")
}

/// Returns a valid sidecar with `count` all-zero blobs.
///
/// The commitment and the proof of such a blob are the point at infinity. Computing them would load
/// the KZG trusted setup, which takes seconds in debug builds, in every test process.
pub fn zero_blob_sidecar(count: usize) -> BlobTransactionSidecar {
    let mut infinity = Bytes48::ZERO;
    infinity[0] = 0xc0;
    BlobTransactionSidecar::new(
        vec![Blob::ZERO; count],
        vec![infinity; count],
        vec![infinity; count],
    )
}

/// Returns init code that deploys `runtime_len` zero bytes as runtime code.
pub fn large_contract_init_code(runtime_len: usize) -> Bytes {
    assert!(runtime_len <= u16::MAX as usize);
    const HEADER_LEN: usize = 15;
    let runtime_len = runtime_len as u16;

    let mut code = Vec::with_capacity(HEADER_LEN + runtime_len as usize);
    code.extend_from_slice(&[0x61, (runtime_len >> 8) as u8, runtime_len as u8]);
    code.extend_from_slice(&[0x61, 0x00, HEADER_LEN as u8]);
    code.extend_from_slice(&[0x60, 0x00, 0x39]);
    code.extend_from_slice(&[0x61, (runtime_len >> 8) as u8, runtime_len as u8]);
    code.extend_from_slice(&[0x60, 0x00, 0xf3]);
    code.resize(HEADER_LEN + runtime_len as usize, 0);
    Bytes::from(code)
}
