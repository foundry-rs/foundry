//! Signing wallet messages with a Tempo configurable account, and verifying wallet message
//! signatures.

use crate::{
    args::rpc_revert_data,
    tempo::{CAST_LOCAL_OWNERS_HINT, tempo_provider},
    tx::decode_revert,
};
use alloy_network::{AnyNetwork, Network, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, b256, hex};
use alloy_provider::{Provider, RootProvider};
use alloy_sol_types::{SolCall, SolError, SolValue, sol};
use clap::Args;
use eyre::{OptionExt, Result, WrapErr};
use foundry_cli::{
    opts::{ConfigurableAccountOpts, RpcOpts, TempoOpts},
    utils::{LoadConfig, get_provider},
};
use foundry_wallets::WalletOpts;
use tempo_contracts::precompiles::{ISignatureVerifier, SIGNATURE_VERIFIER_ADDRESS};
use tempo_primitives::transaction::{PrimitiveSignature, TempoSignature};

#[derive(Debug, Args)]
#[command(
    next_help_heading = "Tempo configurable account",
    mut_arg("tempo_configurable_account", |arg| {
        arg.conflicts_with_all(["browser", "p256", "key_type", "tempo_access_key"])
            .long_help("Sign as this configurable account with its current owner quorum (Tempo T14).")
    }),
    mut_arg("tempo_config", |arg| arg.requires("tempo_configurable_account")),
    mut_arg("tempo_owner", |arg| arg.requires("tempo_configurable_account")),
    // Only `--tempo.configurable-account` selects the account here.
    mut_arg("tempo_eoa", |arg| arg.hide(true))
)]
pub struct ConfigurableSignOpts {
    #[command(flatten)]
    pub(super) opts: ConfigurableAccountOpts,
}

impl ConfigurableSignOpts {
    pub(super) async fn sign(
        self,
        account: Address,
        hash: B256,
        mut wallet: WalletOpts,
        rpc: &RpcOpts,
    ) -> Result<Bytes> {
        if let Some(from) = wallet.from.take() {
            eyre::ensure!(
                from == account,
                "--from {from} does not match the configurable account {account}"
            );
        }
        let (mut signer, _) = wallet.maybe_signer().await?;
        let tempo = TempoOpts { configurable: self.opts, ..Default::default() };
        let signer = tempo
            .configurable_account_signer(
                &rpc.load_config()?,
                &wallet,
                &mut signer,
                CAST_LOCAL_OWNERS_HINT,
            )
            .await?
            .ok_or_eyre("expected a Tempo configurable account")?;
        Ok(signer.sign_hash(hash).await?.to_bytes())
    }
}

sol! {
    function isValidSignature(bytes32 hash, bytes signature) external view returns (bytes4);

    error ERC6492DeployFailed(bytes error);
}

/// The suffix that marks an ERC-6492 signature of a contract that may not be deployed yet.
const ERC6492_MAGIC: B256 =
    b256!("0x6492649264926492649264926492649264926492649264926492649264926492");

/// Creation code of `ValidateSigOffchain`, the off-chain validator of the ERC-6492 reference
/// implementation (<https://eips.ethereum.org/EIPS/eip-6492#reference-implementation>), which
/// deploys `UniversalSigValidator` and asks it.
///
/// Built from the Solidity block of `ERCS/erc-6492.md` at ethereum/ERCs@8dd085d with
/// `solc-0.8.30 --optimize --optimize-runs 200 --evm-version paris --metadata-hash none
/// --no-cbor-metadata --bin`.
///
/// With `abi.encode(signer, hash, signature)` appended, it deploys the account through the
/// signature's factory call when the account has no code, calls `isValidSignature`, and returns
/// one byte: `0x01` for a valid signature.
const VALIDATE_SIG_OFFCHAIN: &[u8] = &hex!(
    "608060405234801561001057600080fd5b50604051610d65380380610d6583398101604081905261002f9161"
    "0124565b600060405161003d906100dd565b604051809103906000f080158015610059573d6000803e3d6000"
    "fd5b5090506000816001600160a01b0316638f0684308686866040518463ffffffff1660e01b815260040161"
    "008e93929190610201565b6020604051808303816000875af11580156100ad573d6000803e3d6000fd5b5050"
    "50506040513d601f19601f820116820180604052508101906100d1919061024a565b9050806000526001601f"
    "f35b610af18061027483390190565b634e487b7160e01b600052604160045260246000fd5b60005b83811015"
    "61011b578181015183820152602001610103565b50506000910152565b600080600060608486031215610139"
    "57600080fd5b83516001600160a01b038116811461015057600080fd5b602085015160408601519194509250"
    "6001600160401b0381111561017357600080fd5b8401601f8101861361018457600080fd5b80516001600160"
    "401b0381111561019d5761019d6100ea565b604051601f8201601f19908116603f011681016001600160401b"
    "03811182821017156101cb576101cb6100ea565b6040528181528282016020018810156101e357600080fd5b"
    "6101f4826020830160208601610100565b8093505050509250925092565b60018060a01b0384168152826020"
    "8201526060604082015260008251806060840152610234816080850160208701610100565b601f01601f1916"
    "91909101608001949350505050565b60006020828403121561025c57600080fd5b8151801515811461026c57"
    "600080fd5b939250505056fe6080604052348015600f57600080fd5b50610ad28061001f6000396000f3fe60"
    "8060405234801561001057600080fd5b50600436106100415760003560e01c806376be4cea14610046578063"
    "8f0684301461006d57806398ef1ed814610080575b600080fd5b61005961005436600461070d565b61009356"
    "5b604051901515815260200160405180910390f35b61005961007b366004610792565b610537565b61005961"
    "008e366004610792565b6105b6565b60006001600160a01b0387163b6060827f649264926492649264926492"
    "649264926492649264926492649264926492649288886100d16020826107ee565b6100dd928b929061081556"
    "5b6100e69161083f565b14905080156101c6576000606089828a6101016020826107ee565b9261010e939291"
    "90610815565b81019061011b9190610902565b9550909250905084158061012c5750865b156101bf57600080"
    "836001600160a01b03168360405161014c91906109a1565b6000604051808303816000865af19150503d8060"
    "008114610189576040519150601f19603f3d011682016040523d82523d6000602084013e61018e565b606091"
    "505b5091509150816101bc5780604051639d0d6e2d60e01b81526004016101b391906109e9565b6040518091"
    "0390fd5b50505b5050610200565b87878080601f016020809104026020016040519081016040528093929190"
    "8181526020018383808284376000920191909152509294505050505b808061020c5750600083115b1561036f"
    "57604051630b135d3f60e11b81526001600160a01b038b1690631626ba7e9061023f908c908690600401610a"
    "03565b602060405180830381865afa925050508015610278575060408051601f3d908101601f191682019092"
    "5261027591810190610a1c565b60015b6102f4573d8080156102a6576040519150601f19603f3d0116820160"
    "40523d82523d6000602084013e6102ab565b606091505b50851580156102ba5750600084115b156102d95761"
    "02ce8b8b8b8b8b6001610093565b94505050505061052d565b80604051636f2a959960e01b81526004016101"
    "b391906109e9565b6001600160e01b03198116630b135d3f60e11b14801581610313575086155b801561031f"
    "5750600085115b1561033f576103338c8c8c8c8c6001610093565b9550505050505061052d565b8415801561"
    "034a5750825b8015610354575087155b1561036357806000526001601ffd5b945061052d9350505050565b60"
    "4187146103e55760405162461bcd60e51b815260206004820152603a60248201527f5369676e617475726556"
    "616c696461746f72237265636f7665725369676e657260448201527f3a20696e76616c6964207369676e6174"
    "757265206c656e67746800000000000060648201526084016101b3565b60006103f46020828a8c610815565b"
    "6103fd9161083f565b9050600061040f604060208b8d610815565b6104189161083f565b905060008a8a6040"
    "81811061042f5761042f610a46565b919091013560f81c915050601b811480159061044f57508060ff16601c"
    "14155b156104b25760405162461bcd60e51b815260206004820152602d60248201527f5369676e6174757265"
    "56616c696461746f723a20696e76616c6964207369676e60448201526c617475726520762076616c75656098"
    "1b60648201526084016101b3565b6040805160008152602081018083528e905260ff83169181019190915260"
    "608101849052608081018390526001600160a01b038e169060019060a0016020604051602081039080840390"
    "855afa158015610510573d6000803e3d6000fd5b505050602060405103516001600160a01b03161496505050"
    "505050505b9695505050505050565b604051633b5f267560e11b815260009030906376be4cea906105689088"
    "908890889088906001908990600401610a5c565b6020604051808303816000875af1158015610587573d6000"
    "803e3d6000fd5b505050506040513d601f19601f820116820180604052508101906105ab9190610ab5565b90"
    "505b949350505050565b604051633b5f267560e11b815260009030906376be4cea906105e690889088908890"
    "889088908190600401610a5c565b6020604051808303816000875af192505050801561062157506040805160"
    "1f3d908101601f1916820190925261061e91810190610ab5565b60015b610697573d80801561064f57604051"
    "9150601f19603f3d011682016040523d82523d6000602084013e610654565b606091505b5080516001819003"
    "610693578160008151811061067357610673610a46565b6020910101516001600160f81b031916600160f81b"
    "1492506105ae915050565b8082fd5b90506105ae565b6001600160a01b03811681146106b357600080fd5b50"
    "565b60008083601f8401126106c857600080fd5b50813567ffffffffffffffff8111156106e057600080fd5b"
    "6020830191508360208285010111156106f857600080fd5b9250929050565b80151581146106b357600080fd"
    "5b60008060008060008060a0878903121561072657600080fd5b86356107318161069e565b95506020870135"
    "9450604087013567ffffffffffffffff81111561075457600080fd5b61076089828a016106b6565b90955093"
    "50506060870135610774816106ff565b91506080870135610784816106ff565b809150509295509295509295"
    "565b600080600080606085870312156107a857600080fd5b84356107b38161069e565b935060208501359250"
    "604085013567ffffffffffffffff8111156107d657600080fd5b6107e2878288016106b6565b959894975095"
    "50505050565b8181038181111561080f57634e487b7160e01b600052601160045260246000fd5b9291505056"
    "5b6000808585111561082557600080fd5b8386111561083257600080fd5b5050820193919092039150565b80"
    "35602083101561080f57600019602084900360031b1b1692915050565b634e487b7160e01b60005260416004"
    "5260246000fd5b600082601f83011261088457600080fd5b813567ffffffffffffffff81111561089e576108"
    "9e61085d565b604051601f8201601f19908116603f0116810167ffffffffffffffff811182821017156108cd"
    "576108cd61085d565b6040528181528382016020018510156108e557600080fd5b8160208501602083013760"
    "00918101602001919091529392505050565b60008060006060848603121561091757600080fd5b8335610922"
    "8161069e565b9250602084013567ffffffffffffffff81111561093e57600080fd5b61094a86828701610873"
    "565b925050604084013567ffffffffffffffff81111561096757600080fd5b61097386828701610873565b91"
    "50509250925092565b60005b83811015610998578181015183820152602001610980565b5050600091015256"
    "5b600082516109b381846020870161097d565b9190910192915050565b600081518084526109d58160208601"
    "6020860161097d565b601f01601f19169290920160200192915050565b6020815260006109fc602083018461"
    "09bd565b9392505050565b8281526040602082015260006105ae60408301846109bd565b6000602082840312"
    "15610a2e57600080fd5b81516001600160e01b0319811681146109fc57600080fd5b634e487b7160e01b6000"
    "52603260045260246000fd5b6001600160a01b03871681526020810186905260a06040820181905281018490"
    "52838560c0830137600060c085830181019190915292151560608201529015156080820152601f909201601f"
    "1916909101019392505050565b600060208284031215610ac757600080fd5b81516109fc816106ff56"
);

/// Verifies that `address` signed `hash`.
///
/// An ERC-6492 signature is checked by simulating the account's deployment and then
/// `isValidSignature` in a single `eth_call`. Configurable account approvals are checked against
/// the current commitment. ECDSA and post-quantum signatures are checked locally. With an RPC, a
/// contract at `address`, including an EIP-7702 delegated account, is first asked through
/// ERC-1271 `isValidSignature`.
pub(super) async fn verify(
    address: Address,
    hash: B256,
    signature: Bytes,
    rpc: &RpcOpts,
) -> Result<bool> {
    if signature.ends_with(ERC6492_MAGIC.as_slice()) {
        let provider = rpc_provider(rpc)?
            .ok_or_eyre("verifying an ERC-6492 signature requires an RPC; pass --rpc-url")?;
        return verify_erc6492(&provider, address, hash, signature).await;
    }
    let parsed = TempoSignature::from_bytes(&signature)
        .map_err(eyre::Report::msg)
        .wrap_err("invalid signature");
    if matches!(parsed, Ok(TempoSignature::ConfigurableAccount(_))) {
        let (_, provider) = tempo_provider(rpc)?;
        return match ISignatureVerifier::new(SIGNATURE_VERIFIER_ADDRESS, provider)
            .verifyConfigurableAccount(address, hash, signature)
            .call()
            .await
        {
            // The verifier reverts when the owner approvals don't sign this hash.
            Err(err)
                if err.as_decoded_error::<ISignatureVerifier::InvalidSignature>().is_some() =>
            {
                Ok(false)
            }
            res => {
                res.wrap_err("could not verify the configurable account signature on the Tempo RPC")
            }
        };
    }
    let local = parsed.and_then(|sig| match sig {
        TempoSignature::Primitive(PrimitiveSignature::Secp256k1(sig)) => {
            Ok(sig.recover_address_from_prehash(&hash)? == address)
        }
        TempoSignature::Primitive(
            sig @ (PrimitiveSignature::MlDsa65(_) | PrimitiveSignature::SlhDsa128s(_)),
        ) => Ok(sig.recover_signer(&hash).is_ok_and(|signer| signer == address)),
        _ => eyre::bail!("expected an ECDSA, post-quantum or Tempo configurable account signature"),
    });
    let Some(provider) = rpc_provider(rpc)? else { return local };
    match has_code(&provider, address).await {
        Ok(true) => {}
        Ok(false) => return local,
        // An RPC that does not answer leaves the signature to the local check, as without one.
        Err(err) => {
            sh_warn!("{err:#}; verifying the signature locally")?;
            return local;
        }
    }
    // As ERC-6492 orders it, a contract at `address` is asked through ERC-1271 before ecrecover.
    if verify_erc1271(&provider, address, hash, signature).await? {
        return Ok(true);
    }
    // An EIP-7702 delegate without ERC-1271 still accepts a signature of the account's own key.
    // Any other signature the contract rejected fails, even when it does not parse locally.
    Ok(local.unwrap_or(false))
}

/// Returns a provider for the configured RPC, or `None` when none is configured, so that
/// verification stays offline without one.
fn rpc_provider(rpc: &RpcOpts) -> Result<Option<RootProvider<AnyNetwork>>> {
    let config = match rpc.load_config_no_warnings() {
        Ok(config) => config,
        // Without an RPC flag or `ETH_RPC_URL`, a project config that fails to load stays offline.
        Err(_) if rpc.url(None)?.is_none() => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    match config.get_rpc_url() {
        None => Ok(None),
        // An `eth_rpc_url` with an unset environment variable also stays offline.
        Some(Err(_)) if rpc.url(None)?.is_none() => Ok(None),
        Some(_) => Ok(Some(get_provider(&config)?)),
    }
}

/// Returns whether `address` has code, which includes an EIP-7702 delegation.
async fn has_code(provider: &RootProvider<AnyNetwork>, address: Address) -> Result<bool> {
    let code = provider
        .get_code_at(address)
        .await
        .wrap_err_with(|| format!("could not get the code of {address} from the RPC"))?;
    Ok(!code.is_empty())
}

/// Asks the contract at `address` whether `signature` is valid for `hash`, as ERC-1271 defines.
async fn verify_erc1271(
    provider: &RootProvider<AnyNetwork>,
    address: Address,
    hash: B256,
    signature: Bytes,
) -> Result<bool> {
    let request = <AnyNetwork as Network>::TransactionRequest::default()
        .with_to(address)
        .with_input(isValidSignatureCall { hash, signature }.abi_encode());
    match provider.call(request).await {
        // Like OpenZeppelin's `SignatureChecker`, only the magic value as a full ABI word counts.
        Ok(output) => Ok(output.get(..32)
            == Some(B256::right_padding_from(&isValidSignatureCall::SELECTOR).as_slice())),
        // A contract rejects a signature by reverting as well as by returning another value.
        Err(err) if rpc_revert_data(&err).is_some() => Ok(false),
        Err(err) => Err(err).wrap_err(format!("could not call isValidSignature on {address}")),
    }
}

/// Verifies an ERC-6492 signature with the reference validator in a deployless `eth_call`, which
/// deploys a counterfactual account only within the simulation.
async fn verify_erc6492(
    provider: &RootProvider<AnyNetwork>,
    address: Address,
    hash: B256,
    signature: Bytes,
) -> Result<bool> {
    let code = [VALIDATE_SIG_OFFCHAIN, &(address, hash, signature).abi_encode_params()].concat();
    let request = <AnyNetwork as Network>::TransactionRequest::default().with_deploy_code(code);
    let err = match provider.call(request).await {
        Ok(output) => match output.as_ref() {
            [valid] => return Ok(*valid == 1),
            _ => eyre::bail!("unexpected ERC-6492 validator output: {output}"),
        },
        Err(err) => err,
    };
    let Some(data) = rpc_revert_data(&err) else {
        return Err(err).wrap_err("could not verify the ERC-6492 signature on the RPC");
    };
    // The validator also retries the factory call of a deployed account as a call that prepares
    // it, so a failed factory call is only an error for an account without code.
    if let Some(failed) = data.and_then(|data| ERC6492DeployFailed::abi_decode(&data).ok())
        && !has_code(provider, address).await?
    {
        let reason = match failed.error.is_empty() {
            true => "no revert data".to_string(),
            false => decode_revert(&failed.error, true).await.unwrap_or(failed.error.to_string()),
        };
        eyre::bail!("the ERC-6492 factory call did not deploy {address}: {reason}");
    }
    // The validator reverts when `isValidSignature` reverts.
    Ok(false)
}
