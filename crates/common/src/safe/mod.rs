//! Safe smart account contracts, signing, and Transaction Service client.

use clap::ValueEnum;

pub mod contracts;
pub mod multisend;
pub mod service;
pub mod signing;

/// Safe call operation type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
#[repr(u8)]
pub enum SafeOperation {
    #[default]
    Call = 0,
    DelegateCall = 1,
}
