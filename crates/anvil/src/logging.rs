//! User facing Logger

use parking_lot::RwLock;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tracing::{Metadata, subscriber::Interest};
use tracing_subscriber::{Layer, layer::Context};

/// The target that identifies the events intended to be logged to stdout
pub(crate) const NODE_USER_LOG_TARGET: &str = "node::user";

/// The target that identifies the events coming from the `console.log` invocations.
pub(crate) const EVM_CONSOLE_LOG_TARGET: &str = "node::console";

/// The target that identifies RPC method-call events (e.g. `eth_sendTransaction`).
///
/// These are only logged to stdout if the verbosity is at least [`RPC_LOG_MIN_VERBOSITY`].
pub(crate) const NODE_RPC_LOG_TARGET: &str = "node::rpc";

/// The minimum verbosity (`-v` count) at which RPC method names are logged.
pub const RPC_LOG_MIN_VERBOSITY: u8 = 1;

/// The minimum verbosity (`-v` count) at which execution traces are printed, as if
/// `--print-traces` was set.
pub const TRACE_PRINT_MIN_VERBOSITY: u8 = 2;

/// A logger that listens for node related events and displays them.
///
/// This layer is intended to be used as filter for `NODE_USER_LOG_TARGET` events that will
/// eventually be logged to stdout
#[derive(Clone, Debug, Default)]
pub struct NodeLogLayer {
    state: LoggingManager,
}

impl NodeLogLayer {
    /// Returns a new instance of this layer
    pub const fn new(state: LoggingManager) -> Self {
        Self { state }
    }

    /// Returns true if events with the given target should currently be logged.
    fn is_target_enabled(&self, target: &str) -> bool {
        if !self.state.is_enabled() {
            return false;
        }
        match target {
            NODE_USER_LOG_TARGET | EVM_CONSOLE_LOG_TARGET => true,
            NODE_RPC_LOG_TARGET => self.state.verbosity() >= RPC_LOG_MIN_VERBOSITY,
            _ => false,
        }
    }
}

/// Returns true if the target is one of the node targets handled by [`NodeLogLayer`].
fn is_node_target(target: &str) -> bool {
    matches!(target, NODE_USER_LOG_TARGET | EVM_CONSOLE_LOG_TARGET | NODE_RPC_LOG_TARGET)
}

// use `Layer`'s filter function to globally enable/disable node events
impl<S> Layer<S> for NodeLogLayer
where
    S: tracing::Subscriber,
{
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if is_node_target(metadata.target()) { Interest::sometimes() } else { Interest::never() }
    }

    fn enabled(&self, metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        self.is_target_enabled(metadata.target())
    }
}

/// Contains the configuration of the logger
#[derive(Clone, Debug)]
pub struct LoggingManager {
    /// Whether the logger is currently enabled
    pub enabled: Arc<RwLock<bool>>,
    /// The verbosity level (number of `-v` flags), which controls the scope of logged events.
    verbosity: Arc<AtomicU8>,
}

impl LoggingManager {
    /// Returns true if logging is currently enabled
    pub fn is_enabled(&self) -> bool {
        *self.enabled.read()
    }

    /// Updates the `enabled` state
    pub fn set_enabled(&self, enabled: bool) {
        let mut current = self.enabled.write();
        *current = enabled;
    }

    /// Returns the current verbosity level
    pub fn verbosity(&self) -> u8 {
        self.verbosity.load(Ordering::Relaxed)
    }

    /// Updates the verbosity level
    pub fn set_verbosity(&self, verbosity: u8) {
        self.verbosity.store(verbosity, Ordering::Relaxed);
    }
}

impl Default for LoggingManager {
    fn default() -> Self {
        Self { enabled: Arc::new(RwLock::new(true)), verbosity: Arc::new(AtomicU8::new(0)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::{prelude::*, registry::LookupSpan};

    /// Records the targets of all events that reach it.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<(String, Level)>>>);

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Recorder {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let meta = event.metadata();
            self.0.lock().unwrap().push((meta.target().to_string(), *meta.level()));
        }
    }

    fn emit_all() {
        macro_rules! emit {
            ($target:literal) => {
                tracing::error!(target: $target, "e");
                tracing::warn!(target: $target, "w");
                tracing::info!(target: $target, "i");
                tracing::debug!(target: $target, "d");
                tracing::trace!(target: $target, "t");
            };
        }
        emit!("node::user");
        emit!("node::console");
        emit!("node::rpc");
        emit!("node");
        emit!("backend");
    }

    fn recorded(manager: &LoggingManager) -> Vec<(String, Level)> {
        let recorder = Recorder::default();
        let subscriber = tracing_subscriber::registry()
            .with(NodeLogLayer::new(manager.clone()))
            .with(recorder.clone());
        tracing::subscriber::with_default(subscriber, emit_all);
        recorder.0.lock().unwrap().clone()
    }

    fn all_levels(target: &str) -> Vec<(String, Level)> {
        [Level::ERROR, Level::WARN, Level::INFO, Level::DEBUG, Level::TRACE]
            .into_iter()
            .map(|level| (target.to_string(), level))
            .collect()
    }

    #[test]
    fn enabled_targets_by_verbosity() {
        assert_eq!(NODE_USER_LOG_TARGET, "node::user");
        assert_eq!(EVM_CONSOLE_LOG_TARGET, "node::console");
        assert_eq!(NODE_RPC_LOG_TARGET, "node::rpc");

        let manager = LoggingManager::default();
        assert_eq!(manager.verbosity(), 0);

        let base = [all_levels("node::user"), all_levels("node::console")].concat();
        let with_rpc = [base.clone(), all_levels("node::rpc")].concat();

        for verbosity in 0..=5 {
            manager.set_verbosity(verbosity);
            let expected = if verbosity >= RPC_LOG_MIN_VERBOSITY { &with_rpc } else { &base };
            assert_eq!(&recorded(&manager), expected, "verbosity {verbosity}");
        }

        // Disabling the logger silences every target, regardless of verbosity.
        manager.set_enabled(false);
        assert!(recorded(&manager).is_empty());
        manager.set_verbosity(0);
        assert!(recorded(&manager).is_empty());
    }

    #[test]
    fn verbosity_is_shared_between_clones() {
        let manager = LoggingManager::default();
        let layer = NodeLogLayer::new(manager.clone());
        assert!(!layer.is_target_enabled(NODE_RPC_LOG_TARGET));
        manager.set_verbosity(RPC_LOG_MIN_VERBOSITY);
        assert!(layer.is_target_enabled(NODE_RPC_LOG_TARGET));
        assert!(layer.is_target_enabled(NODE_USER_LOG_TARGET));
        assert!(!layer.is_target_enabled("node"));
    }
}
