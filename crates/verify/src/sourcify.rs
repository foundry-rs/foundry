use crate::{
    provider::{
        ExternalVerificationContext, VerificationContext, VerificationProvider,
        VerificationProviderType,
    },
    utils::ensure_solc_build_metadata,
    verify::{ContractLanguage, VerifyArgs, VerifyCheckArgs, parse_http_verifier_url},
};
use alloy_primitives::Address;
use async_trait::async_trait;
use eyre::{Context, Result, eyre};
use foundry_common::retry::RetryError;
use futures::{FutureExt, StreamExt};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::{future::Future as StdFuture, pin::Pin, time::Duration};
use url::Url;

pub static SOURCIFY_URL: &str = "https://sourcify.dev/server/";

/// The type that can verify a contract on `sourcify`
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct SourcifyVerificationProvider {
    /// The last accepted submission, resubmitted if its job fails on a server fault.
    submission: Option<SourcifySubmission>,
}

#[async_trait]
impl VerificationProvider for SourcifyVerificationProvider {
    fn provider_type(&self) -> VerificationProviderType {
        VerificationProviderType::Sourcify
    }

    async fn preflight_verify_check(
        &mut self,
        args: VerifyArgs,
        context: VerificationContext,
    ) -> Result<()> {
        let _ = self.prepare_verify_request(&args, &context).await?;
        Ok(())
    }

    async fn submit(
        &mut self,
        args: VerifyArgs,
        context: VerificationContext,
    ) -> Result<Option<VerifyCheckArgs>> {
        let body = self.prepare_verify_request(&args, &context).await?;
        self.submit_and_record(SourcifySubmission { args, body, target: context.target_name }).await
    }

    fn submit_external(
        &mut self,
        args: VerifyArgs,
        context: ExternalVerificationContext,
    ) -> Pin<Box<dyn StdFuture<Output = Result<Option<VerifyCheckArgs>>> + '_>> {
        Box::pin(async move {
            let target = context.target.clone();
            let body = Self::prepare_external_verify_request(&args, context);
            self.submit_and_record(SourcifySubmission { args, body, target }).await
        })
    }

    async fn check(&self, mut args: VerifyCheckArgs) -> Result<()> {
        let mut resubmissions = args.retry.retries;
        loop {
            let Some(error) = self.poll_job(&args).await? else { return Ok(()) };

            // The job is final, so only a new submission can recover from a server fault.
            let is_server_fault = error.is_server_fault();
            let report = error.into_report();
            let Some(submission) =
                self.submission.as_ref().filter(|_| is_server_fault && resubmissions > 0)
            else {
                return Err(report.wrap_err("Checking verification result failed"));
            };
            resubmissions -= 1;

            let delay = args.retry.delay;
            sh_warn!(
                "{report}; resubmitting in {delay} seconds ({resubmissions} tries remaining)"
            )?;
            tokio::time::sleep(Duration::from_secs(delay.into())).await;

            match self.submit_verify_request(submission).await? {
                Some(check_args) => args = check_args,
                None => return Ok(()),
            }
        }
    }
}

fn sanitize_remote_message(message: &str) -> String {
    message.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).take(512).collect()
}

const MAX_RESPONSE_BODY: usize = 1024 * 1024;

fn verification_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(foundry_common::DEFAULT_USER_AGENT)
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .wrap_err("Failed to create Sourcify HTTP client")
}

async fn read_capped_body(response: reqwest::Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        eyre::ensure!(
            body.len().saturating_add(chunk.len()) <= MAX_RESPONSE_BODY,
            "Sourcify response body exceeds 1 MiB"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl SourcifyVerificationProvider {
    fn prepare_external_verify_request(
        args: &VerifyArgs,
        context: ExternalVerificationContext,
    ) -> SourcifyVerifyRequest {
        SourcifyVerifyRequest {
            std_json_input: (*context.standard_json_input).clone(),
            compiler_version: context.compiler_version.to_string(),
            contract_identifier: context.target,
            creation_transaction_hash: args.creation_transaction_hash.map(|hash| hash.to_string()),
        }
    }

    /// Submits the request and keeps it, so that [`VerificationProvider::check`] can resubmit it.
    async fn submit_and_record(
        &mut self,
        submission: SourcifySubmission,
    ) -> Result<Option<VerifyCheckArgs>> {
        let check_args = self.submit_verify_request(&submission).await?;
        self.submission = Some(submission);
        Ok(check_args)
    }

    async fn submit_verify_request(
        &self,
        submission: &SourcifySubmission,
    ) -> Result<Option<VerifyCheckArgs>> {
        let SourcifySubmission { args, body, target } = submission;
        if !args.skip_is_verified_check && self.is_contract_verified(args).await? {
            sh_status!(
                "Contract [{}] {:?} is already verified. Skipping verification.",
                target,
                args.address.to_string()
            )?;

            return Ok(None);
        }

        trace!(provider = "Sourcify", address = %args.address, target, "submitting verification request");

        let chain_id = args.etherscan.chain.unwrap_or_default().id();
        let url =
            Self::get_verify_url(args.verifier.verifier_url.as_deref(), chain_id, args.address)?;
        let client = verification_client()?;

        let resp = args
            .retry
            .into_retry()
            .run_async(|| {
                async {
                    sh_status!("Submitting verification for [{}] {}.", target, args.address)?;
                    let response = client
                        .post(&url)
                        .header("Content-Type", "application/json")
                        .body(serde_json::to_string(body)?)
                        .send()
                        .await?;

                    let status = response.status();
                    match status {
                        StatusCode::CONFLICT => {
                            sh_status!("Contract source code already fully verified")?;
                            Ok(None)
                        }
                        StatusCode::ACCEPTED => {
                            let text = read_capped_body(response).await?;
                            let verify_response: SourcifyVerificationResponse =
                                serde_json::from_slice(&text)
                                    .wrap_err("Failed to parse Sourcify verification response")?;
                            Ok(Some(verify_response))
                        }
                        _ => {
                            eyre::bail!(
                                "Sourcify verification request for address ({}) failed with status code {status}",
                                args.address,
                            );
                        }
                    }
                }
                .boxed()
            })
            .await?;

        if let Some(resp) = resp {
            eyre::ensure!(
                !resp.verification_id.is_empty()
                    && resp.verification_id.len() <= 512
                    && !matches!(resp.verification_id.as_str(), "." | ".."),
                "Sourcify returned an invalid verification job ID"
            );
            let display_id = sanitize_remote_message(&resp.verification_id);
            let job_url = Self::get_job_ui_url(
                args.verifier.verifier_url.as_deref(),
                resp.verification_id.clone(),
            )?;
            sh_status!(
                "Submitted contract for verification:\n\tVerification Job ID: `{}`\n\tURL: {}",
                display_id,
                job_url
            )?;
            if args.print_submission_result_to_stdout {
                sh_println!("{}\t{}", display_id, job_url)?;
            }
            Ok(Some(VerifyCheckArgs {
                id: resp.verification_id,
                etherscan: args.etherscan.clone(),
                retry: args.retry,
                verifier: args.verifier.clone(),
            }))
        } else {
            Ok(None)
        }
    }

    /// Polls the job until it completes, and returns the error it completed with, if any.
    async fn poll_job(&self, args: &VerifyCheckArgs) -> Result<Option<SourcifyErrorResponse>> {
        let url = Self::get_job_status_url(args.verifier.verifier_url.as_deref(), args.id.clone())?;

        args.retry
            .into_retry()
            .run_async_until_break(|| async {
                let response = verification_client()
                    .map_err(RetryError::Break)?
                    .get(&url)
                    .send()
                    .await
                    .wrap_err("Failed to request verification status")
                    .map_err(RetryError::Retry)?;

                if response.status() == StatusCode::NOT_FOUND {
                    return Err(RetryError::Break(eyre!(
                        "No verification job found for ID {}",
                        sanitize_remote_message(&args.id)
                    )));
                }

                if !response.status().is_success() {
                    return Err(RetryError::Retry(eyre!(
                        "Failed to request verification status with status code {}",
                        response.status()
                    )));
                }

                let job_response: SourcifyJobResponse = serde_json::from_slice(
                    &read_capped_body(response).await.map_err(RetryError::Retry)?,
                )
                .wrap_err("Failed to parse job response")
                .map_err(RetryError::Retry)?;

                match job_response.into_status() {
                    SourcifyJobStatus::Pending => {
                        Err(RetryError::Retry(eyre!("Verification is still pending...")))
                    }
                    SourcifyJobStatus::AlreadyVerified => {
                        let _ = sh_status!("Contract source code already verified");
                        Ok(None)
                    }
                    SourcifyJobStatus::Failed(error) => Ok(Some(error)),
                    SourcifyJobStatus::Verified { match_status } => {
                        if let Some(contract_status) = match_status {
                            let _ = sh_status!(
                                "Contract successfully verified:\nStatus: `{}`",
                                sanitize_remote_message(&contract_status),
                            );
                        }
                        Ok(None)
                    }
                }
            })
            .await
            .wrap_err("Checking verification result failed")
    }

    /// Returns the Sourcify base URL, failing on an invalid explicit URL instead of falling back
    /// to the public endpoint.
    fn get_base_url(verifier_url: Option<&str>) -> Result<Url> {
        let mut url = parse_http_verifier_url(verifier_url.unwrap_or(SOURCIFY_URL), "Sourcify")?;
        if !url.path().ends_with('/') {
            url.set_path(&format!("{}/", url.path()));
        }
        Ok(url)
    }

    fn get_verify_url(
        verifier_url: Option<&str>,
        chain_id: u64,
        contract_address: Address,
    ) -> Result<String> {
        let base_url = Self::get_base_url(verifier_url)?;
        Ok(format!("{base_url}v2/verify/{chain_id}/{contract_address}"))
    }

    fn get_job_status_url(verifier_url: Option<&str>, job_id: String) -> Result<String> {
        Self::get_job_url(verifier_url, &["v2", "verify"], &job_id)
    }

    fn get_job_ui_url(verifier_url: Option<&str>, job_id: String) -> Result<String> {
        Self::get_job_url(verifier_url, &["verify-ui", "jobs"], &job_id)
    }

    fn get_job_url(verifier_url: Option<&str>, path: &[&str], job_id: &str) -> Result<String> {
        let base_url = Self::get_base_url(verifier_url)?;
        let job_id = encode_path_segment(job_id);
        Ok(format!("{base_url}{}/{job_id}", path.join("/")))
    }

    fn get_lookup_url(
        verifier_url: Option<&str>,
        chain_id: u64,
        contract_address: Address,
    ) -> Result<String> {
        let base_url = Self::get_base_url(verifier_url)?;
        Ok(format!("{base_url}v2/contract/{chain_id}/{contract_address}"))
    }

    /// Configures the API request to the sourcify API using the given [`VerifyArgs`].
    async fn prepare_verify_request(
        &self,
        args: &VerifyArgs,
        context: &VerificationContext,
    ) -> Result<SourcifyVerifyRequest> {
        // Reject an invalid explicit URL before preparing any source.
        Self::get_base_url(args.verifier.verifier_url.as_deref())?;
        let lang = args.detect_language(context);
        let contract_identifier = format!(
            "{}:{}",
            context
                .target_path
                .strip_prefix(context.project.root())
                .unwrap_or(context.target_path.as_path())
                .display(),
            context.target_name
        );
        let creation_transaction_hash = args.creation_transaction_hash.map(|h| h.to_string());

        match lang {
            ContractLanguage::Solidity => {
                let input = context.get_solc_standard_json_input()?;

                let std_json_input = serde_json::to_value(&input)
                    .wrap_err("Failed to serialize standard json input")?;
                let compiler_version =
                    ensure_solc_build_metadata(context.request_compiler_version())
                        .await?
                        .to_string();

                Ok(SourcifyVerifyRequest {
                    std_json_input,
                    compiler_version,
                    contract_identifier,
                    creation_transaction_hash,
                })
            }
            ContractLanguage::Vyper => {
                let input = context.get_vyper_standard_json_input()?;
                let std_json_input = serde_json::to_value(&input)
                    .wrap_err("Failed to serialize vyper json input")?;

                let compiler_version = context.compiler_version.to_string();

                Ok(SourcifyVerifyRequest {
                    std_json_input,
                    compiler_version,
                    contract_identifier,
                    creation_transaction_hash,
                })
            }
        }
    }

    async fn is_contract_verified(&self, args: &VerifyArgs) -> Result<bool> {
        let chain_id = args.etherscan.chain.unwrap_or_default().id();
        let url =
            Self::get_lookup_url(args.verifier.verifier_url.as_deref(), chain_id, args.address)?;

        match verification_client()?.get(&url).send().await {
            Ok(response) => {
                if response.status().is_success() {
                    let contract_response: SourcifyContractResponse =
                        serde_json::from_slice(&read_capped_body(response).await?)
                            .wrap_err("Failed to parse contract response")?;

                    let creation_exact = contract_response
                        .creation_match
                        .as_ref()
                        .is_some_and(|s| s == "exact_match");

                    let runtime_exact = contract_response
                        .runtime_match
                        .as_ref()
                        .is_some_and(|s| s == "exact_match");

                    Ok(creation_exact && runtime_exact)
                } else {
                    Ok(false)
                }
            }
            Err(error) => Err(error).wrap_err_with(|| {
                format!("Failed to query verification status for {}", args.address)
            }),
        }
    }
}

fn encode_path_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[(byte >> 4) as usize]));
            encoded.push(char::from(HEX[(byte & 0x0f) as usize]));
        }
    }
    encoded
}

/// A verification request with the arguments needed to submit it again.
#[derive(Clone, Debug)]
struct SourcifySubmission {
    args: VerifyArgs,
    body: SourcifyVerifyRequest,
    target: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcifyVerifyRequest {
    std_json_input: serde_json::Value,
    compiler_version: String,
    contract_identifier: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    creation_transaction_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcifyVerificationResponse {
    verification_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcifyJobResponse {
    is_job_completed: bool,
    contract: Option<SourcifyContractResponse>,
    error: Option<SourcifyErrorResponse>,
}

impl SourcifyJobResponse {
    /// Resolves the job's state from its completion flag, error and contract fields.
    fn into_status(self) -> SourcifyJobStatus {
        if !self.is_job_completed {
            return SourcifyJobStatus::Pending;
        }
        match self.error {
            Some(error) if error.custom_code == "already_verified" => {
                SourcifyJobStatus::AlreadyVerified
            }
            Some(error) => SourcifyJobStatus::Failed(error),
            None => SourcifyJobStatus::Verified {
                match_status: self.contract.and_then(|contract| contract.match_status),
            },
        }
    }
}

/// The state of a Sourcify verification job.
#[derive(Debug)]
enum SourcifyJobStatus {
    /// The job has not completed yet; check again.
    Pending,
    /// The job completed because the contract was already verified.
    AlreadyVerified,
    /// The job completed with an error.
    Failed(SourcifyErrorResponse),
    /// The job completed without an error, with the match Sourcify reported, if any.
    Verified { match_status: Option<String> },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcifyContractResponse {
    #[serde(rename = "match")]
    match_status: Option<String>,
    creation_match: Option<String>,
    runtime_match: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcifyErrorResponse {
    custom_code: String,
    message: String,
}

impl SourcifyErrorResponse {
    /// Returns `true` if the server failed to run the job, rather than rejecting the contract.
    ///
    /// `container_error` is reported by Tempo's verifier when no compiler container is reachable.
    fn is_server_fault(&self) -> bool {
        matches!(self.custom_code.as_str(), "internal_error" | "container_error")
    }

    fn into_report(self) -> eyre::Report {
        eyre!(
            "Verification job failed:\nError Code: `{}`\nMessage: `{}`",
            sanitize_remote_message(&self.custom_code),
            sanitize_remote_message(&self.message)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use foundry_cli::utils::LoadConfig;
    use foundry_common::compile::ProjectCompiler;
    use foundry_config::Config;
    use foundry_test_utils::{forgetest, util::SOLC_VERSION};
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn external_request_preserves_raw_input_and_target() {
        let args =
            VerifyArgs::parse_from(["foundry-cli", "0xd8509bee9c9bf012282ad33aba0d87241baf5064"]);
        let input = json!({
            "language": "Solidity",
            "settings": { "unknownSetting": { "futureField": true } },
            "unknownTopLevel": [1, 2, 3]
        });
        let context = ExternalVerificationContext {
            config: Config::default(),
            compiler_version: "0.8.30+commit.73712a01".parse().unwrap(),
            standard_json_input: std::sync::Arc::new(input.clone()),
            target: "contracts/Unknown.sol:ExactTarget".to_string(),
        };

        let request = SourcifyVerificationProvider::prepare_external_verify_request(&args, context);
        assert_eq!(request.std_json_input, input);
        assert_eq!(request.contract_identifier, "contracts/Unknown.sol:ExactTarget");
        assert_eq!(request.compiler_version, "0.8.30+commit.73712a01");
    }

    #[test]
    fn job_response_status() {
        let status = |body: serde_json::Value| {
            serde_json::from_value::<SourcifyJobResponse>(body).unwrap().into_status()
        };
        assert!(matches!(
            status(json!({ "isJobCompleted": false, "contract": null, "error": null })),
            SourcifyJobStatus::Pending
        ));
        assert!(matches!(
            status(json!({
                "isJobCompleted": true,
                "error": { "customCode": "already_verified", "message": "" }
            })),
            SourcifyJobStatus::AlreadyVerified
        ));
        assert!(matches!(
            status(json!({
                "isJobCompleted": true,
                "contract": { "match": "match" },
                "error": { "customCode": "internal_error", "message": "boom" }
            })),
            SourcifyJobStatus::Failed(error) if error.custom_code == "internal_error"
        ));
        assert!(matches!(
            status(json!({ "isJobCompleted": true, "contract": { "match": "exact_match" } })),
            SourcifyJobStatus::Verified { match_status: Some(m) } if m == "exact_match"
        ));
        assert!(matches!(
            status(json!({ "isJobCompleted": true, "contract": null })),
            SourcifyJobStatus::Verified { match_status: None }
        ));
    }

    #[test]
    fn job_urls_encode_opaque_ids_as_one_path_segment() {
        let id = "job a+b/part?query#fragment\n".to_string();
        let status = SourcifyVerificationProvider::get_job_status_url(None, id.clone()).unwrap();
        let ui = SourcifyVerificationProvider::get_job_ui_url(None, id).unwrap();
        let encoded = "job%20a%2Bb%2Fpart%3Fquery%23fragment%0A";
        assert!(status.ends_with(&format!("v2/verify/{encoded}")), "{status}");
        assert!(ui.ends_with(&format!("verify-ui/jobs/{encoded}")), "{ui}");
        assert_eq!(encode_path_segment("."), "%2E");
        assert_eq!(encode_path_segment(".."), "%2E%2E");
    }

    #[tokio::test]
    async fn check_reports_error_with_null_contract() {
        let body = json!({
            "isJobCompleted": true,
            "contract": null,
            "error": {
                "customCode": "internal_error",
                "message": "too many connections from this IP"
            }
        })
        .to_string();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_url = format!("http://{}/server", server.local_addr().unwrap());
        let server_thread = thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut request = [0; 4096];
            let bytes_read = socket.read(&mut request).unwrap();
            assert!(
                std::str::from_utf8(&request[..bytes_read])
                    .unwrap()
                    .starts_with("GET /server/v2/verify/job-id ")
            );
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
        });

        let args = VerifyCheckArgs::parse_from([
            "foundry-cli",
            "job-id",
            "--verifier-url",
            &server_url,
            "--retries",
            "1",
            "--delay",
            "0",
        ]);
        let error = SourcifyVerificationProvider::default().check(args).await.unwrap_err();
        server_thread.join().unwrap();

        let error = format!("{error:?}");
        assert!(error.contains("Error Code: `internal_error`"), "{error}");
        assert!(error.contains("Message: `too many connections from this IP`"), "{error}");
    }

    /// Submits a contract and checks it against a server that answers with `responses` in order.
    ///
    /// Returns the check result and the request lines that the server received.
    async fn submit_and_check(
        responses: Vec<(&'static str, serde_json::Value)>,
    ) -> (Result<()>, Vec<String>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_url = format!("http://{}/server", server.local_addr().unwrap());
        let (requests_tx, requests_rx) = mpsc::channel();
        // Not joined, so that a missing request fails the test instead of blocking it.
        thread::spawn(move || {
            for (status, body) in responses {
                let (socket, _) = server.accept().unwrap();
                let mut reader = BufReader::new(socket);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut content_length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(len) = header.to_lowercase().strip_prefix("content-length:") {
                        content_length = len.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; content_length]).unwrap();
                requests_tx.send(request_line.trim().to_string()).unwrap();

                let body = body.to_string();
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .unwrap();
            }
        });

        let args = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "--skip-is-verified-check",
            "--chain",
            "1",
            "--verifier-url",
            &server_url,
            "--retries",
            "1",
            "--delay",
            "0",
        ]);
        let context = ExternalVerificationContext {
            config: Config::default(),
            compiler_version: "0.8.30+commit.73712a01".parse().unwrap(),
            standard_json_input: std::sync::Arc::new(json!({})),
            target: "src/Counter.sol:Counter".to_string(),
        };
        let mut provider = SourcifyVerificationProvider::default();
        let check_args = provider.submit_external(args, context).await.unwrap().unwrap();
        let result = provider.check(check_args).await;
        (result, requests_rx.try_iter().collect())
    }

    fn failed_job(code: &str) -> serde_json::Value {
        json!({
            "isJobCompleted": true,
            "contract": null,
            "error": { "customCode": code, "message": "failed" }
        })
    }

    const SUBMIT_REQUEST: &str =
        "POST /server/v2/verify/1/0xd8509bEE9C9BF012282ad33ABa0d87241bAf5064 HTTP/1.1";

    #[tokio::test]
    async fn check_resubmits_after_server_fault() {
        for code in ["container_error", "internal_error"] {
            let (result, requests) = submit_and_check(vec![
                ("202 Accepted", json!({ "verificationId": "job-1" })),
                ("200 OK", failed_job(code)),
                ("202 Accepted", json!({ "verificationId": "job-2" })),
                ("200 OK", json!({ "isJobCompleted": true, "contract": { "match": "match" } })),
            ])
            .await;
            result.unwrap();
            assert_eq!(
                requests,
                [
                    SUBMIT_REQUEST,
                    "GET /server/v2/verify/job-1 HTTP/1.1",
                    SUBMIT_REQUEST,
                    "GET /server/v2/verify/job-2 HTTP/1.1",
                ]
            );
        }
    }

    #[tokio::test]
    async fn check_stops_resubmitting_when_retries_run_out() {
        let (result, requests) = submit_and_check(vec![
            ("202 Accepted", json!({ "verificationId": "job-1" })),
            ("200 OK", failed_job("container_error")),
            ("202 Accepted", json!({ "verificationId": "job-2" })),
            ("200 OK", failed_job("container_error")),
        ])
        .await;
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "Checking verification result failed: Verification job failed:\nError Code: `container_error`\nMessage: `failed`"
        );
        assert_eq!(requests.len(), 4);
    }

    #[tokio::test]
    async fn check_does_not_resubmit_rejected_contract() {
        let (result, requests) = submit_and_check(vec![
            ("202 Accepted", json!({ "verificationId": "job-1" })),
            ("200 OK", failed_job("no_match")),
        ])
        .await;
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "Checking verification result failed: Verification job failed:\nError Code: `no_match`\nMessage: `failed`"
        );
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn check_rejects_invalid_explicit_url_instead_of_public_fallback() {
        for (verifier_url, expected) in [
            ("127.0.0.1:5555", "invalid Sourcify URL: relative URL without a base"),
            ("", "invalid Sourcify URL: relative URL without a base"),
            (
                "https://user:password-secret@example.invalid:bad/server?api_key=query-secret",
                "invalid Sourcify URL: invalid port number",
            ),
            (
                "ftp://user:password-secret@example.invalid/server?api_key=query-secret",
                "invalid Sourcify URL: URL scheme must be http or https",
            ),
        ] {
            let args = VerifyCheckArgs::parse_from([
                "foundry-cli",
                "job-id",
                "--verifier-url",
                verifier_url,
                "--retries",
                "1",
                "--delay",
                "0",
            ]);
            let error = SourcifyVerificationProvider::default().check(args).await.unwrap_err();
            assert_eq!(format!("{error:#}"), expected);
        }
    }

    #[tokio::test]
    async fn verification_client_follows_redirects() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_url = format!("http://{}", target.local_addr().unwrap());
        let target_thread = thread::spawn(move || {
            let (mut socket, _) = target.accept().unwrap();
            let mut request = [0; 4096];
            let bytes_read = socket.read(&mut request).unwrap();
            assert!(std::str::from_utf8(&request[..bytes_read]).unwrap().starts_with("GET "));
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nredirected",
                )
                .unwrap();
        });

        let source = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_url = format!("http://{}", source.local_addr().unwrap());
        let source_thread = thread::spawn(move || {
            let (mut socket, _) = source.accept().unwrap();
            let mut request = [0; 4096];
            let bytes_read = socket.read(&mut request).unwrap();
            assert!(bytes_read > 0);
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .unwrap();
        });

        let response = verification_client()
            .unwrap()
            .get(source_url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        source_thread.join().unwrap();
        target_thread.join().unwrap();
        assert_eq!(response, "redirected");
    }

    #[forgetest]
    async fn creates_correct_verify_request_body(prj: _) {
        prj.add_source("Counter", "contract Counter {}");

        let args = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "src/Counter.sol:Counter",
            "--compiler-version",
            SOLC_VERSION,
            "--root",
            &prj.root().to_string_lossy(),
        ]);

        let context = args.resolve_context().await.unwrap();
        let provider = SourcifyVerificationProvider::default();
        let request = provider.prepare_verify_request(&args, &context).await.unwrap();

        assert_eq!(request.compiler_version, "0.8.38+commit.1835d247");
        assert_eq!(request.contract_identifier, "src/Counter.sol:Counter");
        assert!(request.creation_transaction_hash.is_none());

        assert!(request.std_json_input.is_object());
        let json_obj = request.std_json_input.as_object().unwrap();
        assert!(json_obj.contains_key("sources"));
        assert!(json_obj.contains_key("settings"));

        let sources = json_obj.get("sources").unwrap().as_object().unwrap();
        assert!(sources.contains_key("src/Counter.sol"));
        let counter_source = sources.get("src/Counter.sol").unwrap().as_object().unwrap();
        let content = counter_source.get("content").unwrap().as_str().unwrap();
        assert!(content.contains("contract Counter {}"));
    }

    #[forgetest]
    async fn keeps_solar_compiler_version(prj: _) {
        prj.add_source("Counter", "contract Counter {}");

        let solar_version = format!("{SOLC_VERSION}+commit.d9f23fb.solar.0.2.0");
        let args = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "src/Counter.sol:Counter",
            "--compiler-version",
            &solar_version,
            "--root",
            &prj.root().to_string_lossy(),
        ]);

        // Cache the artifacts under the plain version, as for a Solar build.
        let mut config = args.load_config().unwrap();
        config.solc = Some(SOLC_VERSION.into());
        ProjectCompiler::new().quiet(true).compile(&config.project().unwrap()).unwrap();

        let context = args.resolve_context().await.unwrap();
        let provider = SourcifyVerificationProvider::default();
        let request = provider.prepare_verify_request(&args, &context).await.unwrap();

        assert_eq!(request.compiler_version, solar_version);
    }

    // A solc release that built a restricted file carries an internal tag, which the request drops
    // when it comes from the artifact ID of an address-only verification.
    #[forgetest]
    async fn drops_svm_tag(prj: _) {
        prj.add_source("Counter", "contract Counter {}");
        let args = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "--root",
            &prj.root().to_string_lossy(),
        ]);
        let config = args.load_config().unwrap();
        let context = VerificationContext::new(
            prj.root().join("src/Counter.sol"),
            "Counter".into(),
            format!("{SOLC_VERSION}+commit.73712a01.svm").parse().unwrap(),
            config.clone(),
            config.compiler_settings().unwrap(),
        )
        .unwrap();
        let provider = SourcifyVerificationProvider::default();
        let request = provider.prepare_verify_request(&args, &context).await.unwrap();

        assert_eq!(request.compiler_version, format!("{SOLC_VERSION}+commit.73712a01"));
    }

    // Solar builds a target restricted to it with its own version, which the request sends, while
    // the input keeps the settings of the pinned release.
    #[cfg(unix)]
    #[forgetest]
    async fn sends_restricted_solar_version(prj: _) {
        prj.add_source("Pinned", "pragma solidity =0.8.19; contract Pinned {}");
        let solar = prj.root().join("solar");
        let solar_version = "0.8.38+commit.3a70399.solar.0.2.0";
        std::fs::write(&solar, format!("#!/bin/sh\necho \"Version: {solar_version}\"\n")).unwrap();
        std::fs::set_permissions(&solar, std::fs::Permissions::from_mode(0o755)).unwrap();
        prj.update_config(|config| {
            config.compilation_restrictions = serde_json::from_value(json!([
                { "paths": "src/Pinned.sol", "compiler": solar }
            ]))
            .unwrap();
        });

        let args = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "src/Pinned.sol:Pinned",
            "--compiler-version",
            "0.8.19+commit.3a70399.solar.0.2.0",
            "--root",
            &prj.root().to_string_lossy(),
        ]);
        let context = args.resolve_context().await.unwrap();
        let provider = SourcifyVerificationProvider::default();
        let request = provider.prepare_verify_request(&args, &context).await.unwrap();

        assert_eq!(request.compiler_version, solar_version);
        assert_eq!(request.std_json_input["settings"]["evmVersion"], "paris");
    }
}
