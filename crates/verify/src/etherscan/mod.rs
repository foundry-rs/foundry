use crate::{
    VerifierArgs,
    provider::{
        ExternalVerificationContext, VerificationContext, VerificationProvider,
        VerificationProviderType,
    },
    utils::ensure_solc_build_metadata,
    verify::{ContractLanguage, VerifyArgs, VerifyCheckArgs},
};
use alloy_dyn_abi::JsonAbiExt;
use alloy_primitives::hex;
use alloy_provider::Provider;
use alloy_rpc_types::TransactionTrait;
use eyre::{Context, OptionExt, Result, eyre};
use foundry_block_explorers::{
    Client,
    errors::EtherscanError,
    verify::{CodeFormat, VerifyContract},
};
use foundry_cli::{
    opts::EtherscanOpts,
    utils::{LoadConfig, get_provider, read_constructor_args_file},
};
use foundry_common::{abi::encode_args, retry::RetryError};
use foundry_compilers::{Artifact, artifacts::BytecodeObject};
use foundry_config::Config;
use foundry_evm::constants::DEFAULT_CREATE2_DEPLOYER;
use regex::Regex;
use semver::BuildMetadata;
use std::{fmt::Debug, future::Future as StdFuture, pin::Pin, sync::LazyLock, time::Duration};

mod flatten;

mod standard_json;

pub static RE_BUILD_COMMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?P<commit>commit\.[0-9,a-f]{8})").unwrap());

#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct EtherscanVerificationProvider;

/// The contract source provider for [EtherscanVerificationProvider]
///
/// Returns source, contract_name and the source [CodeFormat]
trait EtherscanSourceProvider: Send + Sync + Debug {
    fn source(
        &self,
        args: &VerifyArgs,
        context: &VerificationContext,
    ) -> Result<(String, String, CodeFormat)>;
}

#[async_trait::async_trait]
impl VerificationProvider for EtherscanVerificationProvider {
    fn provider_type(&self) -> VerificationProviderType {
        VerificationProviderType::Etherscan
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
        let (etherscan, verify_args) = self.prepare_verify_request(&args, &context).await?;
        self.submit_verify_request(args, etherscan, verify_args).await
    }

    fn submit_external(
        &mut self,
        args: VerifyArgs,
        context: ExternalVerificationContext,
    ) -> Pin<Box<dyn StdFuture<Output = Result<Option<VerifyCheckArgs>>> + '_>> {
        Box::pin(async move {
            let etherscan = self.client(&args.etherscan, &args.verifier, &context.config)?;
            let verify_args = self.create_external_verify_request(&args, &context)?;
            self.submit_verify_request(args, etherscan, verify_args).await
        })
    }

    /// Executes the command to check verification status on Etherscan
    async fn check(&self, args: VerifyCheckArgs) -> Result<()> {
        let config = args.load_config()?;
        let etherscan = self.client(&args.etherscan, &args.verifier, &config)?;
        args.retry
            .into_retry()
            .run_async_until_break(|| async {
                let resp = etherscan
                    .check_contract_verification_status(args.id.clone())
                    .await
                    .wrap_err("Failed to request verification status")
                    .map_err(RetryError::Retry)?;

                trace!(status = %resp.status, "Received Etherscan verification response");

                let _ = sh_status!(
                    "Contract verification status:\nResponse: `{}`\nDetails: `{}`",
                    sanitize_remote_message(&resp.message),
                    sanitize_remote_message(&resp.result)
                );

                match VerificationCheckStatus::classify(&resp.status, &resp.result) {
                    VerificationCheckStatus::Pending => {
                        Err(RetryError::Retry(eyre!("Verification is still pending...")))
                    }
                    VerificationCheckStatus::UnableToVerify => {
                        Err(RetryError::Retry(eyre!("Unable to verify.")))
                    }
                    VerificationCheckStatus::AlreadyVerified => {
                        let _ = sh_status!("Contract source code already verified");
                        Ok(())
                    }
                    VerificationCheckStatus::Failed => Err(RetryError::Break(eyre!(
                        "Contract verification failed:\nStatus: `{}`\nResult: `{}`",
                        resp.status,
                        sanitize_remote_message(&resp.result)
                    ))),
                    VerificationCheckStatus::Verified => {
                        let _ = sh_status!("Contract successfully verified");
                        Ok(())
                    }
                    VerificationCheckStatus::Finished => Ok(()),
                }
            })
            .await
            .wrap_err("Checking verification result failed")
    }
}

/// The state of an Etherscan verification job, as reported by its status check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerificationCheckStatus {
    /// The job is queued, or the explorer has not indexed the contract yet; check again.
    Pending,
    /// The explorer could not verify the contract yet; check again.
    UnableToVerify,
    /// The contract was verified before this job.
    AlreadyVerified,
    /// The job failed (status `0`).
    Failed,
    /// The job verified the contract.
    Verified,
    /// The job finished with a result this client does not recognize.
    Finished,
}

impl VerificationCheckStatus {
    /// Classifies a verification status response from its `status` and `result` fields.
    ///
    /// The order matters: explorers report pending and retryable jobs with status `0`.
    fn classify(status: &str, result: &str) -> Self {
        if result == "Pending in queue" || result.starts_with("Error: contract does not exist") {
            Self::Pending
        } else if result == "Unable to verify" {
            Self::UnableToVerify
        } else if result == "Already Verified" {
            Self::AlreadyVerified
        } else if status == "0" {
            Self::Failed
        } else if result == "Pass - Verified" {
            Self::Verified
        } else {
            Self::Finished
        }
    }
}

impl EtherscanVerificationProvider {
    async fn submit_verify_request(
        &self,
        args: VerifyArgs,
        etherscan: Client,
        verify_args: VerifyContract,
    ) -> Result<Option<VerifyCheckArgs>> {
        if !args.skip_is_verified_check
            && self.is_contract_verified(&etherscan, &verify_args).await?
        {
            sh_status!(
                "Contract [{}] {:?} is already verified. Skipping verification.",
                verify_args.contract_name,
                verify_args.address.to_checksum(None)
            )?;

            return Ok(None);
        }

        trace!(
            provider = "Etherscan",
            address = %verify_args.address,
            target = %verify_args.contract_name,
            "submitting verification request"
        );

        let resp = args
            .retry
            .into_retry()
            .run_async(|| async {
                sh_status!(
                    "Submitting verification for [{}] {}.",
                    verify_args.contract_name,
                    verify_args.address
                )?;
                let resp = etherscan
                    .submit_contract_verification(&verify_args)
                    .await
                    .wrap_err("Failed to submit Etherscan contract verification")?;

                trace!(status = %resp.status, "Received Etherscan verification response");

                if resp.status == "0" {
                    if resp.result == "Contract source code already verified"
                        // specific for blockscout response
                        || resp.result == "Smart-contract already verified."
                    {
                        return Ok(None);
                    }

                    if resp.result.starts_with("Unable to locate ContractCode at")
                        || resp.result.starts_with("The address is not a smart contract")
                        || resp.result.starts_with("Address is not a smart-contract")
                    {
                        warn!("{}", sanitize_remote_message(&resp.result));
                        return Err(eyre!(
                            "Could not detect deployment: {}",
                            sanitize_remote_message(&resp.result)
                        ));
                    }

                    warn!(status = %resp.status, "Etherscan verification submission failed");
                    eyre::bail!(
                        "Encountered an error verifying this contract:\nResponse: `{}`\nDetails: `{}`",
                        sanitize_remote_message(&resp.message),
                        sanitize_remote_message(&resp.result)
                    );
                }

                Ok(Some(resp))
            })
            .await?;

        if let Some(resp) = resp {
            let url = etherscan.address_url(args.address);
            let display_id = sanitize_remote_message(&resp.result);
            sh_status!(
                "Submitted contract for verification:\n\tResponse: `{}`\n\tGUID: `{}`\n\tURL: {}",
                sanitize_remote_message(&resp.message),
                display_id,
                url
            )?;
            if args.print_submission_result_to_stdout {
                sh_println!("{}\t{}", display_id, url)?;
            }
            Ok(Some(VerifyCheckArgs {
                id: resp.result,
                etherscan: args.etherscan,
                retry: args.retry,
                verifier: args.verifier,
            }))
        } else {
            sh_status!("Contract source code already verified")?;
            Ok(None)
        }
    }

    fn create_external_verify_request(
        &self,
        args: &VerifyArgs,
        context: &ExternalVerificationContext,
    ) -> Result<VerifyContract> {
        let source = serde_json::to_string(&context.standard_json_input)
            .wrap_err("Failed to serialize standard json input")?;
        let compiler_version = format!("v{}", context.compiler_version);
        let mut request =
            VerifyContract::new(args.address, context.target.clone(), source, compiler_version)
                .constructor_arguments(args.constructor_args.clone())
                .code_format(CodeFormat::StandardJsonInput);
        apply_license_type(&mut request, args.license_type.as_deref());
        Ok(request)
    }

    /// Create a source provider
    fn source_provider(&self, args: &VerifyArgs) -> Box<dyn EtherscanSourceProvider> {
        if args.flatten {
            Box::new(flatten::EtherscanFlattenedSource)
        } else {
            Box::new(standard_json::EtherscanStandardJsonSource)
        }
    }

    /// Configures the API request to the Etherscan API using the given [`VerifyArgs`].
    async fn prepare_verify_request(
        &mut self,
        args: &VerifyArgs,
        context: &VerificationContext,
    ) -> Result<(Client, VerifyContract)> {
        let config = args.load_config()?;
        let etherscan = self.client(&args.etherscan, &args.verifier, &config)?;
        let verify_args = self.create_verify_request(args, context).await?;

        Ok((etherscan, verify_args))
    }

    /// Queries the Etherscan API to verify if the contract is already verified.
    async fn is_contract_verified(
        &self,
        etherscan: &Client,
        verify_contract: &VerifyContract,
    ) -> Result<bool> {
        let check = etherscan.contract_abi(verify_contract.address).await;

        if let Err(err) = check {
            return match err {
                EtherscanError::ContractCodeNotVerified(_) => Ok(false),
                error => Err(error).wrap_err_with(|| {
                    format!("Failed to obtain contract ABI for {}", verify_contract.address)
                }),
            };
        }

        Ok(true)
    }

    /// Create an Etherscan client.
    pub(crate) fn client(
        &self,
        etherscan_opts: &EtherscanOpts,
        verifier_args: &VerifierArgs,
        config: &Config,
    ) -> Result<Client> {
        let chain = etherscan_opts.chain.unwrap_or_default();
        let etherscan_key = etherscan_opts.key();
        let verifier_type = verifier_args.effective_type();
        let verifier_url = verifier_args.verifier_url.as_deref();

        // Verifier is etherscan if explicitly set or if no verifier set (default sourcify) but
        // API key passed.
        let is_etherscan = verifier_type.is_etherscan()
            || (verifier_type.is_sourcify() && etherscan_key.is_some());
        let etherscan_config = match config.get_etherscan_config_with_chain(Some(chain)) {
            Ok(config) => config,
            // The selected URL is authoritative, so an invalid lower-priority endpoint must not
            // prevent creating the client.
            Err(_) if verifier_url.is_some() => None,
            Err(err) => return Err(err.into()),
        };

        let api_url =
            verifier_url.or_else(|| etherscan_config.as_ref().map(|c| c.api_url.as_str()));
        let base_url = etherscan_config
            .as_ref()
            .and_then(|c| c.browser_url.as_deref())
            .or_else(|| chain.etherscan_urls().map(|(_, url)| url));
        let etherscan_key =
            etherscan_key.or_else(|| etherscan_config.as_ref().map(|c| c.key.clone()));

        let mut builder = Client::builder();

        builder = if let Some(api_url) = api_url {
            // we don't want any trailing slashes because this can cause cloudflare issues: <https://github.com/foundry-rs/foundry/pull/6079>
            let api_url = api_url.trim_end_matches('/');
            let base_url = if is_etherscan {
                base_url.unwrap_or(api_url)
            } else {
                // If verifier is not Etherscan then set base url as api url without /api suffix.
                api_url.strip_suffix("/api").unwrap_or(api_url)
            };
            builder.with_api_url(api_url)?.with_url(base_url)?
        } else {
            builder.chain(chain)?
        };

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .wrap_err("Failed to create Etherscan HTTP client")?;
        builder
            .with_client(http)
            .with_api_key(etherscan_key.unwrap_or_default())
            .build()
            .wrap_err("Failed to create Etherscan client")
    }

    /// Creates the `VerifyContract` Etherscan request in order to verify the contract
    ///
    /// If `--flatten` is set to `true` then this will send with [`CodeFormat::SingleFile`]
    /// otherwise this will use the [`CodeFormat::StandardJsonInput`]
    pub async fn create_verify_request(
        &mut self,
        args: &VerifyArgs,
        context: &VerificationContext,
    ) -> Result<VerifyContract> {
        let (source, contract_name, code_format) =
            self.source_provider(args).source(args, context)?;

        let lang = args.detect_language(context);

        let mut compiler_version = context.compiler_version.clone();
        compiler_version.build = match RE_BUILD_COMMIT.captures(compiler_version.build.as_str()) {
            Some(cap) => BuildMetadata::new(cap.name("commit").unwrap().as_str())?,
            _ => BuildMetadata::EMPTY,
        };

        let compiler_version = if matches!(lang, ContractLanguage::Vyper) {
            format!("vyper:{}", compiler_version.to_string().split('+').next().unwrap_or("0.0.0"))
        } else {
            format!("v{}", ensure_solc_build_metadata(context.request_compiler_version()).await?)
        };

        let constructor_args = self.constructor_args(args, context).await?;
        let mut verify_args =
            VerifyContract::new(args.address, contract_name, source, compiler_version)
                .constructor_arguments(constructor_args)
                .code_format(code_format);

        if args.via_ir {
            // we explicitly set this __undocumented__ argument to true if provided by the user,
            // though this info is also available in the compiler settings of the standard json
            // object if standard json is used
            // unclear how Etherscan interprets this field in standard-json mode
            verify_args = verify_args.via_ir(true);
        }

        apply_license_type(&mut verify_args, args.license_type.as_deref());

        if code_format == CodeFormat::SingleFile {
            verify_args = if let Some(optimizations) = args.num_of_optimizations {
                verify_args.optimized().runs(optimizations as u32)
            } else if context.config.optimizer == Some(true) {
                verify_args
                    .optimized()
                    .runs(context.config.optimizer_runs.unwrap_or(200).try_into()?)
            } else {
                verify_args.not_optimized()
            };
        }

        if code_format == CodeFormat::VyperJson {
            verify_args =
                if args.num_of_optimizations.is_some() || context.config.optimizer == Some(true) {
                    verify_args.optimized().runs(1)
                } else {
                    verify_args.not_optimized().runs(0)
                }
        }

        Ok(verify_args)
    }

    /// Return the optional encoded constructor arguments. If the path to
    /// constructor arguments was provided, read them and encode. Otherwise,
    /// return whatever was set in the [VerifyArgs] args.
    async fn constructor_args(
        &mut self,
        args: &VerifyArgs,
        context: &VerificationContext,
    ) -> Result<Option<String>> {
        if let Some(constructor_args_path) = &args.constructor_args_path {
            let abi = context.get_target_abi()?;
            let constructor = abi
                .constructor()
                .ok_or_else(|| eyre!("Can't retrieve constructor info from artifact ABI."))?;
            let values = encode_args(
                &constructor.inputs,
                read_constructor_args_file(constructor_args_path.clone())?,
            )?;
            return Ok(Some(hex::encode(constructor.abi_encode_input(&values)?)));
        }
        if args.guess_constructor_args {
            return Ok(Some(self.guess_constructor_args(args, context).await?));
        }

        Ok(args.constructor_args.clone())
    }

    /// Uses Etherscan API to fetch contract creation transaction.
    /// If transaction is a create transaction or a invocation of default CREATE2 deployer, tries to
    /// match provided creation code with local bytecode of the target contract.
    /// If bytecode match, returns latest bytes of on-chain creation code as constructor arguments.
    async fn guess_constructor_args(
        &mut self,
        args: &VerifyArgs,
        context: &VerificationContext,
    ) -> Result<String> {
        let provider = get_provider(&context.config)?;
        let client = self.client(&args.etherscan, &args.verifier, &context.config)?;

        let creation_data = client.contract_creation_data(args.address).await?;
        let transaction = provider
            .get_transaction_by_hash(creation_data.transaction_hash)
            .await?
            .ok_or_eyre("Transaction not found")?;
        let receipt = provider
            .get_transaction_receipt(creation_data.transaction_hash)
            .await?
            .ok_or_eyre("Couldn't fetch transaction receipt from RPC")?;

        let maybe_creation_code = if receipt.contract_address == Some(args.address) {
            transaction.input()
        } else if transaction.to() == Some(DEFAULT_CREATE2_DEPLOYER) {
            &transaction.input()[32..]
        } else {
            eyre::bail!(
                "Fetching of constructor arguments is not supported for contracts created by contracts"
            );
        };

        let output = context.project.compile_file(&context.target_path)?;
        let artifact = output
            .find(&context.target_path, &context.target_name)
            .ok_or_eyre("Contract artifact wasn't found locally")?;
        let bytecode = artifact
            .get_bytecode_object()
            .ok_or_eyre("Contract artifact does not contain bytecode")?;

        let bytecode = match bytecode.as_ref() {
            BytecodeObject::Bytecode(bytes) => Ok(bytes),
            BytecodeObject::Unlinked(_) => {
                Err(eyre!("You have to provide correct libraries to use --guess-constructor-args"))
            }
        }?;

        if maybe_creation_code.starts_with(bytecode) {
            let constructor_args = &maybe_creation_code[bytecode.len()..];
            let constructor_args = hex::encode(constructor_args);
            sh_status!("Identified constructor arguments: {constructor_args}")?;
            Ok(constructor_args)
        } else {
            eyre::bail!("Local bytecode doesn't match on-chain bytecode");
        }
    }
}

fn sanitize_remote_message(message: &str) -> String {
    message.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).take(512).collect()
}

fn apply_license_type(verify_args: &mut VerifyContract, license_type: Option<&str>) {
    if let Some(license_type) = license_type {
        verify_args.other.insert("licenseType".to_string(), license_type.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use foundry_common::fs;
    use foundry_test_utils::{forgetest, str, util::SOLC_VERSION};
    use tempfile::tempdir;

    #[test]
    fn classifies_verification_check_status() {
        use VerificationCheckStatus::*;
        let cases = [
            ("0", "Pending in queue", Pending),
            ("0", "Error: contract does not exist", Pending),
            ("0", "Unable to verify", UnableToVerify),
            ("1", "Already Verified", AlreadyVerified),
            ("0", "Fail - Unable to verify", Failed),
            ("1", "Pass - Verified", Verified),
            ("1", "Something else", Finished),
        ];
        for (status, result, expected) in cases {
            assert_eq!(VerificationCheckStatus::classify(status, result), expected, "{result}");
        }
    }

    #[test]
    fn external_request_preserves_raw_input_and_target() {
        let args =
            VerifyArgs::parse_from(["foundry-cli", "0xd8509bee9c9bf012282ad33aba0d87241baf5064"]);
        let input = serde_json::json!({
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

        let request =
            EtherscanVerificationProvider.create_external_verify_request(&args, &context).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&request.source).unwrap(), input);
        assert_eq!(request.contract_name, "contracts/Unknown.sol:ExactTarget");
        assert_eq!(request.compiler_version, "v0.8.30+commit.73712a01");
    }

    #[test]
    fn applies_license_type_to_verify_request() {
        let mut verify_args = VerifyContract::new(
            Default::default(),
            "Counter".to_string(),
            "contract Counter {}".to_string(),
            "v0.8.23+commit.f704f362".to_string(),
        );

        apply_license_type(&mut verify_args, Some("13"));

        assert_eq!(verify_args.other.get("licenseType").map(String::as_str), Some("13"));
    }

    #[test]
    fn can_extract_etherscan_verify_config() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        let config = r#"
                [profile.default]

                [etherscan]
                amoy = { key = "dummykey", chain = 80002, url = "https://amoy.polygonscan.com/" }
            "#;

        let toml_file = root.join(Config::FILE_NAME);
        fs::write(toml_file, config).unwrap();

        let args: VerifyArgs = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "src/Counter.sol:Counter",
            "--chain",
            "amoy",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);

        let config = args.load_config().unwrap();

        let etherscan = EtherscanVerificationProvider::default();
        let client = etherscan.client(&args.etherscan, &args.verifier, &config).unwrap();
        // Custom URL from foundry.toml should be used
        assert_eq!(client.etherscan_api_url().as_str(), "https://amoy.polygonscan.com/");

        assert!(format!("{client:?}").contains("dummykey"));

        let args: VerifyArgs = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "src/Counter.sol:Counter",
            "--chain",
            "amoy",
            "--verifier-url",
            "https://verifier-url.com/",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);

        let config = args.load_config().unwrap();

        let etherscan = EtherscanVerificationProvider::default();
        let client = etherscan.client(&args.etherscan, &args.verifier, &config).unwrap();
        assert_eq!(client.etherscan_api_url().as_str(), "https://verifier-url.com/");
        assert!(format!("{client:?}").contains("dummykey"));
    }

    #[test]
    fn can_extract_etherscan_v2_verify_config() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        let config = r#"
                [profile.default]

                [etherscan]
                amoy = { key = "dummykey", chain = 80002, url = "https://amoy.polygonscan.com/" }
            "#;

        let toml_file = root.join(Config::FILE_NAME);
        fs::write(toml_file, config).unwrap();

        let args: VerifyArgs = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "src/Counter.sol:Counter",
            "--verifier",
            "etherscan",
            "--chain",
            "amoy",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);

        let config = args.load_config().unwrap();

        let etherscan = EtherscanVerificationProvider::default();

        let client = etherscan.client(&args.etherscan, &args.verifier, &config).unwrap();

        // Custom URL from foundry.toml should be used
        assert_eq!(client.etherscan_api_url().as_str(), "https://amoy.polygonscan.com/");
        assert!(format!("{client:?}").contains("dummykey"));

        let args: VerifyArgs = VerifyArgs::parse_from([
            "foundry-cli",
            "0xd8509bee9c9bf012282ad33aba0d87241baf5064",
            "src/Counter.sol:Counter",
            "--verifier",
            "etherscan",
            "--chain",
            "amoy",
            "--verifier-url",
            "https://verifier-url.com/",
            "--root",
            root.as_os_str().to_str().unwrap(),
        ]);

        let config = args.load_config().unwrap();

        assert_eq!(args.verifier.effective_type(), VerificationProviderType::Etherscan);

        let etherscan = EtherscanVerificationProvider::default();
        let client = etherscan.client(&args.etherscan, &args.verifier, &config).unwrap();
        assert_eq!(client.etherscan_api_url().as_str(), "https://verifier-url.com/");
        assert!(format!("{client:?}").contains("dummykey"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fails_on_disabled_cache_and_missing_info() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let root_path = root.as_os_str().to_str().unwrap();

        let config = r"
                [profile.default]
                cache = false
            ";

        let toml_file = root.join(Config::FILE_NAME);
        fs::write(toml_file, config).unwrap();

        let address = "0xd8509bee9c9bf012282ad33aba0d87241baf5064";
        let contract_name = "Counter";
        let src_dir = "src";
        fs::create_dir_all(root.join(src_dir)).unwrap();
        let contract_path = format!("{src_dir}/Counter.sol");
        fs::write(root.join(&contract_path), "").unwrap();

        // No compiler argument
        let args = VerifyArgs::parse_from([
            "foundry-cli",
            address,
            &format!("{contract_path}:{contract_name}"),
            "--root",
            root_path,
        ]);
        let result = args.resolve_context().await;
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "If cache is disabled, compiler version must be either provided with `--compiler-version` option or set in foundry.toml"
        );
    }

    #[forgetest]
    async fn respects_path_for_duplicate(prj: _, cmd: _) {
        prj.add_source("Counter1", "contract Counter {}");
        prj.add_source("Counter2", "contract Counter {}");

        cmd.args(["build", "--force"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
...
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

"#]]);

        let args = VerifyArgs::parse_from([
            "foundry-cli",
            "0x0000000000000000000000000000000000000000",
            "src/Counter1.sol:Counter",
            "--root",
            &prj.root().to_string_lossy(),
        ]);
        let context = args.resolve_context().await.unwrap();

        let mut etherscan = EtherscanVerificationProvider::default();
        etherscan.preflight_verify_check(args, context).await.unwrap();
    }

    #[forgetest]
    async fn encodes_constructor_args_from_file(prj: _) {
        let args_path = prj.root().join("constructor-args.json");
        for (name, source, input, expected) in [
            (
                "Mixed",
                "contract Mixed { constructor(uint256, string memory, uint256[] memory) {} }",
                r#"["7", "hello", "[1,2]"]"#,
                concat!(
                    "0000000000000000000000000000000000000000000000000000000000000007",
                    "0000000000000000000000000000000000000000000000000000000000000060",
                    "00000000000000000000000000000000000000000000000000000000000000a0",
                    "0000000000000000000000000000000000000000000000000000000000000005",
                    "68656c6c6f000000000000000000000000000000000000000000000000000000",
                    "0000000000000000000000000000000000000000000000000000000000000002",
                    "0000000000000000000000000000000000000000000000000000000000000001",
                    "0000000000000000000000000000000000000000000000000000000000000002",
                ),
            ),
            ("Empty", "contract Empty { constructor() {} }", "[]", ""),
        ] {
            prj.add_source(name, source);
            fs::write(&args_path, input).unwrap();
            let args = VerifyArgs::parse_from([
                "foundry-cli",
                "0x0000000000000000000000000000000000000000",
                &format!("src/{name}.sol:{name}"),
                "--root",
                &prj.root().to_string_lossy(),
                "--constructor-args-path",
                &args_path.to_string_lossy(),
                "--compiler-version",
                SOLC_VERSION,
            ]);
            let context = args.resolve_context().await.unwrap();
            let mut etherscan = EtherscanVerificationProvider::default();
            let encoded = etherscan.constructor_args(&args, &context).await.unwrap();
            assert_eq!(encoded.as_deref(), Some(expected));

            if name == "Mixed" {
                fs::write(&args_path, r#"["7"]"#).unwrap();
                let error = etherscan.constructor_args(&args, &context).await.unwrap_err();
                assert_eq!(error.to_string(), "encode length mismatch: expected 3 types, got 1");
            }
        }
    }
}
