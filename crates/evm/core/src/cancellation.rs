//! Cancellation of running EVM executions.
//!
//! While a [`CancellationGuard`] is alive, the EVM frames that run on its thread stop once its
//! [`Cancellation`] asks for it. The `JUMPDEST` of the EVMs created meanwhile polls the
//! cancellation, since every loop runs one. An inspector could poll as well, but evm2 runs the
//! frames of an inspector that steps an opcode on a slower interpreter loop. Recursion can do
//! without a `JUMPDEST`, so Foundry's inspector stack also polls at the start of nested frames.
//!
//! The other EVMs keep evm2's `JUMPDEST`: it is among the most frequent opcodes, and the poll would
//! take several times as long as the instruction itself.

use evm2::{
    EvmTypesHost, OpcodeConfig,
    interpreter::{InstrStop, op},
};
use evm2_macros::instruction;
use std::{
    cell::{Cell, RefCell},
    fmt,
    marker::PhantomData,
    sync::Arc,
};

/// How many polls pass between two checks of the cancellation, which can read the clock.
const POLL_INTERVAL: u32 = 64;

/// Decides whether a running execution stops early.
pub trait Cancellation: fmt::Debug + Send + Sync {
    /// Returns whether the execution should stop.
    ///
    /// An execution does not ask again once this returned `true`. Later executions with the same
    /// cancellation do, so it must keep returning `true`.
    fn should_stop(&self) -> bool;
}

/// The cancellation of an execution that runs on this thread.
#[derive(Debug)]
struct Running {
    cancellation: Arc<dyn Cancellation>,
    /// Whether the cancellation stopped the execution.
    cancelled: bool,
}

thread_local! {
    /// How many polls are left until the next check of the cancellation. Never zero between polls.
    static COUNTDOWN: Cell<u32> = const { Cell::new(POLL_INTERVAL) };
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
}

/// Lets a [`Cancellation`] stop the frames of the EVMs that are created and run on this thread
/// while alive.
///
/// An execution without a cancellation needs a guard as well if it can run inside another one: a
/// thread that waits for other threads in the middle of an execution, such as in a cheatcode, can
/// run another test meanwhile, which the cancellation of the waiting one must not stop.
#[derive(Debug)]
pub struct CancellationGuard {
    /// The cancellation of the surrounding execution, which is suspended meanwhile.
    surrounding: Option<Running>,
    /// Keeps the guard on its thread, whose surrounding cancellation it restores.
    _not_send: PhantomData<*const ()>,
}

impl CancellationGuard {
    /// Starts to poll `cancellation`, or none.
    pub fn new(cancellation: Option<Arc<impl Cancellation + 'static>>) -> Self {
        COUNTDOWN.set(POLL_INTERVAL);
        let running = cancellation.map(|cancellation| Running { cancellation, cancelled: false });
        Self { surrounding: RUNNING.replace(running), _not_send: PhantomData }
    }

    /// Returns whether the cancellation stopped a frame.
    pub fn cancelled(&self) -> bool {
        RUNNING.with_borrow(|running| running.as_ref().is_some_and(|running| running.cancelled))
    }
}

impl Drop for CancellationGuard {
    fn drop(&mut self) {
        RUNNING.set(self.surrounding.take());
        poll_soon();
    }
}

/// Returns whether the execution that runs on this thread has a cancellation, which its EVMs must
/// poll.
pub(crate) fn is_active() -> bool {
    RUNNING.with_borrow(Option::is_some)
}

/// Polls the cancellation of the execution that runs on this thread, and returns whether the
/// current frame must stop.
#[inline(always)]
pub fn poll() -> bool {
    let left = COUNTDOWN.get() - 1;
    COUNTDOWN.set(left);
    left == 0 && check()
}

/// Makes the next [`poll`] check the cancellation, for use before an instruction that can run long
/// without polling.
pub fn poll_soon() {
    COUNTDOWN.set(1);
}

/// Checks the cancellation and starts the next countdown.
#[cold]
#[inline(never)]
fn check() -> bool {
    RUNNING.with_borrow_mut(|running| {
        let Some(running) = running else {
            COUNTDOWN.set(POLL_INTERVAL);
            return false;
        };
        running.cancelled = running.cancelled || running.cancellation.should_stop();
        // The callers of a stopped frame stop at their next poll.
        COUNTDOWN.set(if running.cancelled { 1 } else { POLL_INTERVAL });
        running.cancelled
    })
}

/// The `JUMPDEST` instruction, which also polls the cancellation of the execution.
#[instruction]
fn jumpdest() -> Result {
    if poll() { Err(InstrStop::Stop) } else { Ok(()) }
}

/// Makes `JUMPDEST` poll the cancellation of the execution in `config`.
pub(crate) const fn poll_at_jumpdests<T: EvmTypesHost>(config: &mut OpcodeConfig<T>) {
    config.set_instruction::<jumpdest<T>>(op::JUMPDEST, config.static_gas(op::JUMPDEST));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{evm::ForkDb, fork::BlockEnv};
    use alloy_network::AnyNetwork;
    use alloy_primitives::{Address, B256, U256};
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use evm2::evm::DynDatabase;
    use foundry_fork_db::{BlockchainDb, SharedBackend, cache::BlockchainDbMeta};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    /// Counts its checks, and asks to stop once told to.
    #[derive(Debug, Default)]
    struct TestCancellation {
        stop: AtomicBool,
        checks: AtomicU32,
    }

    impl Cancellation for TestCancellation {
        fn should_stop(&self) -> bool {
            self.checks.fetch_add(1, Ordering::Relaxed);
            self.stop.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn checks_the_cancellation_once_per_interval_and_when_told_to() {
        let cancellation = Arc::new(TestCancellation::default());
        let guard = CancellationGuard::new(Some(cancellation.clone()));
        let checks = || cancellation.checks.load(Ordering::Relaxed);

        for interval in 0..3 {
            for _ in 1..POLL_INTERVAL {
                assert!(!poll());
                assert_eq!(checks(), interval);
            }
            assert!(!poll());
            assert_eq!(checks(), interval + 1);
        }
        poll_soon();
        assert!(!poll());
        assert_eq!(checks(), 4);

        // Every poll of a cancelled execution stops a frame, without another check.
        cancellation.stop.store(true, Ordering::Relaxed);
        assert!(!guard.cancelled());
        poll_soon();
        assert!(poll());
        assert!(poll());
        assert!(guard.cancelled());
        assert_eq!(checks(), 5);
    }

    #[test]
    fn checks_the_cancellation_after_every_read_of_a_fork() {
        let provider =
            ProviderBuilder::<_, _, AnyNetwork>::default().connect_mocked_client(Asserter::new());
        let meta = BlockchainDbMeta::new(BlockEnv::default(), "http://localhost".to_string());
        let cache = BlockchainDb::new(meta, None);
        let (address, zero) = (Address::ZERO, U256::ZERO);
        cache.accounts().write().insert(address, Default::default());
        cache.storage().write().insert(address, [(zero, zero)].into_iter().collect());
        cache.block_hashes().write().insert(zero, B256::ZERO);
        let mut fork =
            ForkDb::new(SharedBackend::spawn_backend_thread(provider, cache, None), 1, None);

        let cancellation = Arc::new(TestCancellation::default());
        let _guard = CancellationGuard::new(Some(cancellation.clone()));
        let assert_checks = |checks| {
            assert!(!poll());
            assert_eq!(cancellation.checks.load(Ordering::Relaxed), checks);
        };
        assert_checks(0);
        fork.get_account(&address).unwrap();
        assert_checks(1);
        fork.get_storage(&address, &zero).unwrap();
        assert_checks(2);
        fork.get_block_hash(&zero).unwrap();
        assert_checks(3);
        assert_checks(3);
    }

    #[test]
    fn nested_execution_suspends_the_surrounding_cancellation() {
        let poll_now = || {
            poll_soon();
            poll()
        };
        assert!(!poll_now());

        for nested in [Some(Arc::new(TestCancellation::default())), None] {
            let cancellation = Arc::new(TestCancellation::default());
            cancellation.stop.store(true, Ordering::Relaxed);
            let surrounding = CancellationGuard::new(Some(cancellation));
            let nested = CancellationGuard::new(nested);
            for _ in 0..2 * POLL_INTERVAL {
                assert!(!poll());
            }
            assert!(!nested.cancelled());

            drop(nested);
            assert!(!surrounding.cancelled());
            assert!(poll());
            assert!(surrounding.cancelled());

            drop(surrounding);
            assert!(!poll_now());
        }
    }
}
