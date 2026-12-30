//! Signers of Tempo transactions that are neither a wallet nor a Tempo Accounts access key.

use super::{configurable_account::ConfigurableAccountSigner, pq::PqAccountSigner};
use crate::FoundryTransactionBuilder;
use alloy_network::Network;
use alloy_primitives::Address;
use eyre::Result;
use tempo_alloy::rpc::TempoTransactionRequest;
use tempo_primitives::TempoTxEnvelope;

/// Signs the Tempo transactions of an account with a signature that a wallet cannot make.
#[derive(Clone, Debug)]
pub enum TempoAccountSigner {
    /// The local owners of a configurable account (T14).
    ConfigurableAccount(ConfigurableAccountSigner),
    /// A post-quantum key (T15).
    PostQuantum(PqAccountSigner),
}

impl TempoAccountSigner {
    /// The transaction sender: the account an access key signs for, else the signer's own account.
    pub fn sender(&self) -> Address {
        match self {
            Self::ConfigurableAccount(signer) => signer.sender(),
            Self::PostQuantum(signer) => signer.sender(),
        }
    }

    /// The access key that signs for [`Self::sender`], or `None` when the sender signs itself.
    pub fn access_key(&self) -> Option<Address> {
        match self {
            Self::ConfigurableAccount(signer) => signer.access_key(),
            Self::PostQuantum(signer) => signer.access_key(),
        }
    }

    /// Fails for an access key: Tempo rejects its transactions when their first call is a CREATE.
    pub fn ensure_can_create(&self) -> Result<()> {
        if let Some(key) = self.access_key() {
            eyre::bail!(
                "{key} cannot deploy as an access key of {}: Tempo access keys cannot sign CREATE",
                self.sender()
            );
        }
        Ok(())
    }

    /// Makes `tx` a Tempo transaction from the sender, whose gas estimate models the signature.
    pub fn prepare_request<N: Network>(&self, tx: &mut N::TransactionRequest)
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        match self {
            Self::ConfigurableAccount(signer) => signer.prepare_request::<N>(tx),
            Self::PostQuantum(signer) => signer.prepare_request::<N>(tx),
        }
    }

    /// Signs a filled request.
    pub async fn sign_request(&self, request: TempoTransactionRequest) -> Result<TempoTxEnvelope> {
        match self {
            Self::ConfigurableAccount(signer) => signer.sign_request(request).await,
            Self::PostQuantum(signer) => signer.sign_request(request),
        }
    }
}

impl From<ConfigurableAccountSigner> for TempoAccountSigner {
    fn from(signer: ConfigurableAccountSigner) -> Self {
        Self::ConfigurableAccount(signer)
    }
}

impl From<PqAccountSigner> for TempoAccountSigner {
    fn from(signer: PqAccountSigner) -> Self {
        Self::PostQuantum(signer)
    }
}
