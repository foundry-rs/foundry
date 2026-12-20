//! Azure Key Vault credential resolution.

use alloy_signer_azure::{
    AzureSignerError,
    azure_core::{self, credentials::TokenCredential, error::ErrorKind},
    azure_identity::{
        ClientSecretCredential, DeveloperToolsCredential, DeveloperToolsCredentialOptions,
        Executor, WorkloadIdentityCredential, WorkloadIdentityCredentialOptions,
    },
};
use async_trait::async_trait;
use std::{ffi::OsStr, io, process::Output, sync::Arc, time::Duration};
use tokio::{process::Command, time::timeout};

use crate::error::WalletSignerError;

/// Maximum time to wait for one Azure CLI or Azure Developer CLI command.
///
/// The SDK runs these tools without a time limit, so a hung tool would otherwise block forever.
const DEVELOPER_TOOLS_TIMEOUT: Duration = Duration::from_secs(30);

/// Builds one credential for a wallet or group of wallets using the current environment.
pub(crate) fn credential() -> Result<Arc<dyn TokenCredential>, WalletSignerError> {
    credential_from_env(|key| std::env::var(key).ok())
        .and_then(CredentialSource::build)
        .map_err(|err| Box::new(AzureSignerError::from(err)).into())
}

enum CredentialSource {
    ClientSecret { tenant_id: String, client_id: String, secret: String },
    WorkloadIdentity { tenant_id: String, client_id: String, token_file_path: String },
    DeveloperTools,
}

impl CredentialSource {
    fn build(self) -> azure_core::Result<Arc<dyn TokenCredential>> {
        match self {
            Self::ClientSecret { tenant_id, client_id, secret } => {
                Ok(ClientSecretCredential::new(&tenant_id, client_id, secret.into(), None)?)
            }
            Self::WorkloadIdentity { tenant_id, client_id, token_file_path } => {
                Ok(WorkloadIdentityCredential::new(Some(WorkloadIdentityCredentialOptions {
                    tenant_id: Some(tenant_id),
                    client_id: Some(client_id),
                    token_file_path: Some(token_file_path.into()),
                    ..Default::default()
                }))?)
            }
            Self::DeveloperTools => {
                Ok(DeveloperToolsCredential::new(Some(DeveloperToolsCredentialOptions {
                    executor: Some(Arc::new(TimedCliExecutor(DEVELOPER_TOOLS_TIMEOUT))),
                }))?)
            }
        }
    }
}

/// Selects explicit credentials before falling back to the SDK's developer-tools chain.
fn credential_from_env(
    env: impl Fn(&str) -> Option<String>,
) -> azure_core::Result<CredentialSource> {
    let env = |key: &str| env(key).filter(|value| !value.is_empty());
    let required = |key: &str| {
        env(key).ok_or_else(|| {
            azure_core::Error::with_message(
                ErrorKind::Credential,
                format!("{key} environment variable is required for Azure Key Vault signer"),
            )
        })
    };

    if let Some(secret) = env("AZURE_CLIENT_SECRET") {
        return Ok(CredentialSource::ClientSecret {
            tenant_id: required("AZURE_TENANT_ID")?,
            client_id: required("AZURE_CLIENT_ID")?,
            secret,
        });
    }
    if let Some(token_file_path) = env("AZURE_FEDERATED_TOKEN_FILE") {
        return Ok(CredentialSource::WorkloadIdentity {
            tenant_id: required("AZURE_TENANT_ID")?,
            client_id: required("AZURE_CLIENT_ID")?,
            token_file_path,
        });
    }
    Ok(CredentialSource::DeveloperTools)
}

/// Runs the SDK's `az` and `azd` commands with a time limit.
///
/// The SDK calls the executor for every token request, so refreshes are bounded too. On timeout
/// the shell that the SDK starts is killed; the tool it launched may run until it exits.
#[derive(Debug)]
struct TimedCliExecutor(Duration);

#[async_trait]
impl Executor for TimedCliExecutor {
    async fn run(&self, program: &OsStr, args: &[&OsStr]) -> io::Result<Output> {
        timeout(self.0, Command::new(program).args(args).kill_on_drop(true).output())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no token after {} seconds", self.0.as_secs()),
                )
            })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        move |key| vars.iter().find(|(name, _)| *name == key).map(|(_, value)| value.to_string())
    }

    #[test]
    fn explicit_credentials_require_tenant_and_client_id() {
        for source in
            [("AZURE_CLIENT_SECRET", "secret"), ("AZURE_FEDERATED_TOKEN_FILE", "token-file")]
        {
            for (vars, missing_key) in [
                (vec![source], "AZURE_TENANT_ID"),
                (vec![source, ("AZURE_TENANT_ID", "tenant")], "AZURE_CLIENT_ID"),
            ] {
                let err =
                    credential_from_env(env(&vars)).err().expect("missing credential setting");
                assert_eq!(
                    err.to_string(),
                    format!(
                        "{missing_key} environment variable is required for Azure Key Vault signer"
                    )
                );
            }
        }
    }

    #[test]
    fn selects_azure_credential_source() {
        let vars = [
            ("AZURE_CLIENT_SECRET", "secret"),
            ("AZURE_FEDERATED_TOKEN_FILE", "/token-file"),
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_CLIENT_ID", "client"),
        ];
        assert!(matches!(
            credential_from_env(env(&vars)),
            Ok(CredentialSource::ClientSecret { secret, .. }) if secret == "secret"
        ));
        assert!(matches!(
            credential_from_env(env(&vars[1..])),
            Ok(CredentialSource::WorkloadIdentity { token_file_path, .. }) if token_file_path == "/token-file"
        ));
        assert!(matches!(
            credential_from_env(env(&[
                ("AZURE_CLIENT_SECRET", ""),
                ("AZURE_FEDERATED_TOKEN_FILE", "")
            ])),
            Ok(CredentialSource::DeveloperTools)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_command_times_out_on_every_call() {
        let cli = TimedCliExecutor(Duration::from_secs(1));
        let shell = OsStr::new("/bin/sh");
        let command = |script| [OsStr::new("-c"), OsStr::new(script)];
        let first = cli.run(shell, &command("printf first")).await.unwrap();
        assert_eq!(first.stdout, b"first");

        // The limit is not lifted after a command has succeeded, as it was for the first token.
        let err = cli.run(shell, &command("sleep 2; printf late")).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "no token after 1 seconds");
    }
}
