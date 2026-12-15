#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate tracing;

pub mod backend;
pub mod cache;
pub mod error;

pub use backend::{BackendHandler, ForkBlock, RemoteCallResult, SharedBackend, StateBlockId};
pub use cache::{AccountFetchPolicy, AccountInfo, BlockchainDb, ForkBlockEnv};
pub use error::{DatabaseError, DatabaseResult};

#[cfg(test)]
mod test_utils {
    #[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct BlockEnv {
        pub number: alloy_primitives::U256,
    }
}
