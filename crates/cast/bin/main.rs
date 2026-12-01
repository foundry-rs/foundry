//! The `cast` CLI: a Swiss Army knife for interacting with EVM smart contracts, sending
//! transactions and getting chain data.

use alloy_primitives::Bytes;
use alloy_transport::TransportError;
use cast::args::run;
use foundry_cli::json::{JsonEnvelope, JsonError, JsonMessage, print_json};
use foundry_evm::{backend::rpc_failure_in, decode::RevertDecoder};

#[global_allocator]
static ALLOC: foundry_cli::utils::Allocator = foundry_cli::utils::new_allocator();

fn main() {
    if let Err(err) = run() {
        if foundry_common::shell::is_json() {
            if let Some(err) = err.downcast_ref::<JsonError>() {
                let envelope = JsonEnvelope::failure_with_data(&err.data, err.errors.clone());
                let _ = print_json(&envelope);
                std::process::exit(1);
            }
            // Collect the full error chain into structured error entries.
            let mut errors = err
                .chain()
                .enumerate()
                .map(|(i, e)| {
                    let code = if i == 0 { "cast.error" } else { "cast.error.context" };
                    JsonMessage::error(code, e.to_string())
                })
                .collect::<Vec<_>>();
            if let Some((code, details)) = rpc_code(&err) {
                errors[0].code = code.to_string();
                errors[0].details = Some(details);
            }
            let _ = print_json(&JsonEnvelope::<()>::failure(errors));
        } else {
            let _ = foundry_common::sh_err!("{err:?}");
        }
        std::process::exit(1);
    }
}

/// Returns the `--json` code and details of a failed RPC request in `err`'s chain: `cast.revert`
/// when the node reported a revert, else `rpc.error` or `rpc.transport`.
fn rpc_code(err: &eyre::Report) -> Option<(&'static str, serde_json::Value)> {
    // The innermost transport error is the cause, as in `rpc_failure`.
    let transport = err.chain().filter_map(|e| e.downcast_ref::<TransportError>()).last();
    if let Some(payload) = transport.and_then(TransportError::as_error_resp)
        && (payload.code == 3 || payload.message.to_lowercase().contains("revert"))
    {
        // `as_revert_data` needs "revert" in the message, which a code 3 error may not have.
        let data = payload
            .as_revert_data()
            .or_else(|| serde_json::from_str::<Bytes>(payload.data.as_ref()?.get()).ok())
            .unwrap_or_default();
        let reason = RevertDecoder::new().decode(&data, None);
        return Some(("cast.revert", serde_json::json!({ "data": data, "reason": reason })));
    }
    let rpc = rpc_failure_in(err.as_ref())?;
    Some((rpc.kind(), serde_json::json!(rpc)))
}
