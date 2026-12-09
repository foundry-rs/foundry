/// A `info!` helper macro that emits to the target, the node logger listens for
macro_rules! node_info {
    ($($arg:tt)*) => {
         tracing::info!(target: $crate::logging::NODE_USER_LOG_TARGET, $($arg)*);
    };
}

pub(crate) use node_info;

/// A `info!` helper macro for RPC method-call logs.
///
/// These are only displayed when the node verbosity is at least
/// [`RPC_LOG_MIN_VERBOSITY`](crate::logging::RPC_LOG_MIN_VERBOSITY).
macro_rules! rpc_info {
    ($($arg:tt)*) => {
         tracing::info!(target: $crate::logging::NODE_RPC_LOG_TARGET, $($arg)*);
    };
}

pub(crate) use rpc_info;
