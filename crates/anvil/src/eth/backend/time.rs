//! Manages the block time

use crate::eth::error::BlockchainError;
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

/// Wall clock used for genesis and block timestamps.
pub trait ClockSource: std::fmt::Debug + Send + Sync {
    /// Returns the elapsed time since the Unix epoch.
    fn duration_since_unix_epoch(&self) -> Duration;
}

/// Reads the system wall clock.
#[derive(Debug)]
pub struct SystemClock;

impl ClockSource for SystemClock {
    fn duration_since_unix_epoch(&self) -> Duration {
        duration_since_unix_epoch()
    }
}

/// Manages block time.
#[derive(Clone, Debug)]
pub struct TimeManager {
    state: Arc<RwLock<TimeState>>,
    clock: Arc<dyn ClockSource>,
}

/// Timestamp controls that must be read and committed atomically.
#[derive(Debug, Default)]
struct TimeState {
    offset: i128,
    /// Explicit increases not yet committed, separate from the wall-clock offset.
    time_increase: u64,
    offset_reset_generation: u64,
    last_timestamp: u64,
    last_block_wall_time: u64,
    next_exact_timestamp: Option<TimestampOverride>,
    interval: Option<u64>,
    next_override_generation: u64,
    /// Lets the next block reuse `last_timestamp`, so `evm_setTime(T)` mines a block at `T`.
    allow_equal_once: bool,
    /// Lets blocks without an explicit timestamp share their parent's timestamp.
    allow_equal_timestamps: bool,
    /// Makes the next block on the default path follow its parent plus the pending increases
    /// instead of the wall clock.
    logical_next: bool,
}

#[derive(Clone, Copy, Debug)]
struct TimestampOverride {
    timestamp: u64,
    generation: u64,
}

/// A timestamp prepared for a candidate block but not yet committed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingBlockTimestamp {
    pub(crate) timestamp: u64,
    exact_generation: Option<u64>,
    prepared_offset: i128,
    offset_reset_generation: u64,
    next_offset: Option<i128>,
    time_increase: u64,
}

/// Time controls captured by an in-memory state snapshot.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TimeSnapshot {
    offset: i128,
    last_timestamp: u64,
    next_block_timestamp: Option<u64>,
    time_increase: u64,
    allow_equal_once: bool,
}

/// A temporary additive time increase that can be rolled back after failed manual mining.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingTimeIncrease {
    seconds: u64,
    offset_reset_generation: u64,
}

impl TimeManager {
    pub fn new(start_timestamp: u64) -> Self {
        Self::with_clock(start_timestamp, Arc::new(SystemClock))
    }

    pub(crate) fn with_clock(start_timestamp: u64, clock: Arc<dyn ClockSource>) -> Self {
        let time_manager = Self { state: Default::default(), clock };
        time_manager.reset(start_timestamp);
        time_manager
    }

    /// Resets the current time manager to the given timestamp, resetting the offsets and
    /// next block timestamp option
    pub fn reset(&self, start_timestamp: u64) {
        self.reset_timestamp(start_timestamp, true, None, None, 0, false);
    }

    /// Resets to the given timestamp like [`Self::reset`], but lets later blocks follow the wall
    /// clock when the timestamp is behind it.
    pub(crate) fn reset_to_wall_clock(&self, start_timestamp: u64) {
        let now = self.clock.duration_since_unix_epoch().as_secs() as i128;
        let offset = (start_timestamp as i128 - now).max(0);
        self.reset_timestamp(start_timestamp, true, Some(offset), None, 0, false);
    }

    /// Lets later blocks follow the wall clock when the current time is behind it, keeping the
    /// last timestamp.
    pub(crate) fn catch_up_to_wall_clock(&self) {
        let mut state = self.state.write();
        if state.offset < 0 {
            state.offset = 0;
            state.offset_reset_generation = state.offset_reset_generation.wrapping_add(1);
        }
    }

    /// Sets the current timestamp without changing when the current head was installed.
    ///
    /// The next block may use `timestamp` itself; later blocks strictly increase again.
    pub fn set_time(&self, timestamp: u64) {
        self.reset_timestamp(timestamp, false, None, None, 0, true);
    }

    /// Restores the timestamp and offset captured by a state snapshot.
    pub(crate) fn restore(&self, snapshot: TimeSnapshot) {
        self.reset_timestamp(
            snapshot.last_timestamp,
            true,
            Some(snapshot.offset),
            snapshot.next_block_timestamp,
            snapshot.time_increase,
            snapshot.allow_equal_once,
        );
    }

    fn reset_timestamp(
        &self,
        start_timestamp: u64,
        mark_new_head: bool,
        offset: Option<i128>,
        next_block_timestamp: Option<u64>,
        time_increase: u64,
        allow_equal_once: bool,
    ) {
        let current = self.clock.duration_since_unix_epoch();
        let mut state = self.state.write();
        state.last_timestamp = start_timestamp;
        state.time_increase = time_increase;
        state.allow_equal_once = allow_equal_once;
        state.logical_next = false;
        if mark_new_head {
            state.last_block_wall_time = current.as_millis().try_into().unwrap_or(u64::MAX);
        }
        state.offset =
            offset.unwrap_or_else(|| (start_timestamp as i128) - current.as_secs() as i128);
        state.offset_reset_generation = state.offset_reset_generation.wrapping_add(1);
        state.next_override_generation = state.next_override_generation.wrapping_add(1);
        state.next_exact_timestamp = next_block_timestamp.map(|timestamp| TimestampOverride {
            timestamp,
            generation: state.next_override_generation,
        });
    }

    pub fn offset(&self) -> i128 {
        self.state.read().offset
    }

    pub(crate) fn snapshot(&self) -> TimeSnapshot {
        let state = self.state.read();
        TimeSnapshot {
            offset: state.offset,
            last_timestamp: state.last_timestamp,
            next_block_timestamp: state.next_exact_timestamp.map(|override_| override_.timestamp),
            time_increase: state.time_increase,
            allow_equal_once: state.allow_equal_once,
        }
    }

    /// Returns the UNIX wall time in milliseconds when the current head was installed.
    pub fn last_block_wall_time(&self) -> u64 {
        self.state.read().last_block_wall_time
    }

    /// Records that a new latest block was created.
    pub(crate) fn mark_block_created(&self) {
        self.state.write().last_block_wall_time =
            self.clock.duration_since_unix_epoch().as_millis().try_into().unwrap_or(u64::MAX);
    }

    /// Adds the given `offset` to the already tracked offset and returns the result
    fn add_offset(&self, offset: u64) -> i128 {
        let mut state = self.state.write();
        let next = state.offset.saturating_add(offset as i128);
        trace!(target: "time", "adding timestamp offset={}, total={}", offset, next);
        state.offset = next;
        state.time_increase = state.time_increase.saturating_add(offset);
        next
    }

    /// Jumps forward in time by the given seconds
    ///
    /// This will apply a permanent offset to the natural UNIX Epoch timestamp
    pub fn increase_time(&self, seconds: u64) -> i128 {
        self.add_offset(seconds)
    }

    /// Applies a temporary increase that can be rolled back if mining fails.
    pub(crate) fn apply_time_increase(&self, seconds: u64) -> PendingTimeIncrease {
        self.apply_increase(seconds, false)
    }

    /// Like [`Self::apply_time_increase`], but the next block also ignores wall-clock progress,
    /// so the time spent mining a run of blocks cannot widen the gaps between them.
    pub(crate) fn apply_logical_time_increase(&self, seconds: u64) -> PendingTimeIncrease {
        self.apply_increase(seconds, true)
    }

    fn apply_increase(&self, seconds: u64, logical: bool) -> PendingTimeIncrease {
        let mut state = self.state.write();
        state.logical_next |= logical;
        state.offset = state.offset.saturating_add(seconds as i128);
        state.time_increase = state.time_increase.saturating_add(seconds);
        PendingTimeIncrease { seconds, offset_reset_generation: state.offset_reset_generation }
    }

    /// Reverts a temporary increase unless an absolute time reset superseded it.
    pub(crate) fn revert_time_increase(&self, pending: PendingTimeIncrease) {
        let mut state = self.state.write();
        state.logical_next = false;
        if state.offset_reset_generation == pending.offset_reset_generation {
            state.offset = state.offset.saturating_sub(pending.seconds as i128);
            state.time_increase = state.time_increase.saturating_sub(pending.seconds);
        }
    }

    /// Sets the exact timestamp to use in the next block.
    /// Fails if it's before the last timestamp.
    pub fn set_next_block_timestamp(&self, timestamp: u64) -> Result<(), BlockchainError> {
        trace!(target: "time", "override next timestamp {}", timestamp);
        let mut state = self.state.write();
        if timestamp < state.last_timestamp {
            return Err(BlockchainError::TimestampError(format!(
                "{timestamp} is lower than previous block's timestamp"
            )));
        }
        state.next_override_generation = state.next_override_generation.wrapping_add(1);
        state.next_exact_timestamp =
            Some(TimestampOverride { timestamp, generation: state.next_override_generation });
        Ok(())
    }

    /// Sets an interval to use when computing the next timestamp
    ///
    /// If an interval already exists, this will update the interval, otherwise a new interval will
    /// be set starting with the current timestamp.
    pub fn set_block_timestamp_interval(&self, interval: u64) {
        trace!(target: "time", "set interval {}", interval);
        self.state.write().interval = Some(interval);
    }

    /// Returns the configured block timestamp interval.
    pub(crate) fn block_timestamp_interval(&self) -> Option<u64> {
        self.state.read().interval
    }

    /// Removes the interval if it exists
    pub fn remove_block_timestamp_interval(&self) -> bool {
        if self.state.write().interval.take().is_some() {
            trace!(target: "time", "removed interval");
            true
        } else {
            false
        }
    }

    /// Lets blocks without an explicit timestamp reuse their parent's timestamp, as sub-second
    /// chains do.
    pub fn set_allow_equal_timestamps(&self, allow: bool) {
        self.state.write().allow_equal_timestamps = allow;
    }

    /// Computes the next timestamp without updating internals
    fn compute_next_timestamp(
        state: &TimeState,
        current: i128,
        pin_timestamp: bool,
    ) -> (u64, Option<u64>, Option<i128>) {
        let exact_timestamp = state.next_exact_timestamp;
        let last_timestamp = state.last_timestamp;

        let (mut next_timestamp, update_offset) = if let Some(next) = exact_timestamp {
            (next.timestamp, true)
        } else if let Some(interval) = state.interval {
            (last_timestamp.saturating_add(interval).saturating_add(state.time_increase), false)
        } else {
            // A burst of blocks within one wall-clock second leaves `last_timestamp` ahead of
            // `wall + offset`; keep a pending explicit increase on top of the logical clock so the
            // monotonicity clamp below does not swallow it.
            let logical = last_timestamp.saturating_add(state.time_increase);
            if state.logical_next {
                (logical, false)
            } else {
                let wall = current.saturating_add(state.offset) as u64;
                (wall.max(logical), false)
            }
        };
        // Equal timestamps are only allowed when explicitly requested (exact override, an
        // interval, a zero-interval mine such as `anvil_mine(n, 0)`, or the first block after
        // `evm_setTime`) or enabled for every block with `--allow-equal-timestamps`. Otherwise,
        // on the default path timestamps must strictly increase. The zero-interval
        // flag only allows equality: the timestamp itself still comes from the wall clock or the
        // configured interval.
        let allow_equal = exact_timestamp.is_some()
            || pin_timestamp
            || state.interval.is_some()
            || state.allow_equal_once
            || state.allow_equal_timestamps;
        let too_low = if allow_equal {
            next_timestamp < last_timestamp
        } else {
            next_timestamp <= last_timestamp
        };
        if too_low {
            next_timestamp = last_timestamp.saturating_add(1);
        }
        let next_offset = update_offset.then_some((next_timestamp as i128) - current);
        (next_timestamp, exact_timestamp.map(|exact| exact.generation), next_offset)
    }

    /// Prepares the next timestamp without consuming a one-shot override.
    pub(crate) fn prepare_next_timestamp(&self, pin_timestamp: bool) -> PendingBlockTimestamp {
        self.prepare_next_timestamp_inner(None, pin_timestamp)
    }

    /// Prepares a logical block clock, using explicit controls instead of elapsed wall time.
    ///
    /// `increment` is the whole-second carry supplied by the chain's block schedule. The
    /// minimum keeps a sub-second rollover monotonic even when an override repeats the parent.
    #[cfg(any(feature = "base", test))]
    pub(crate) fn prepare_next_timestamp_with_increment(
        &self,
        increment: u64,
        minimum: u64,
    ) -> PendingBlockTimestamp {
        self.prepare_next_timestamp_inner(Some((increment, minimum)), false)
    }

    fn prepare_next_timestamp_inner(
        &self,
        schedule: Option<(u64, u64)>,
        pin_timestamp: bool,
    ) -> PendingBlockTimestamp {
        let current = self.clock.duration_since_unix_epoch().as_secs() as i128;
        let state = self.state.read();
        let (timestamp, exact_generation, next_offset) =
            if let Some((increment, minimum)) = schedule {
                let timestamp = state
                    .next_exact_timestamp
                    .map_or_else(
                        || {
                            state
                                .last_timestamp
                                .saturating_add(state.interval.unwrap_or(increment))
                                .saturating_add(state.time_increase)
                        },
                        |next| next.timestamp,
                    )
                    .max(minimum);
                (
                    timestamp,
                    state.next_exact_timestamp.map(|next| next.generation),
                    Some(timestamp as i128 - current),
                )
            } else {
                Self::compute_next_timestamp(&state, current, pin_timestamp)
            };
        PendingBlockTimestamp {
            timestamp,
            exact_generation,
            prepared_offset: state.offset,
            offset_reset_generation: state.offset_reset_generation,
            next_offset,
            time_increase: state.time_increase,
        }
    }

    /// Commits a timestamp after its candidate block finalized successfully.
    pub(crate) fn commit_next_timestamp(&self, pending: PendingBlockTimestamp) {
        let mut state = self.state.write();
        if pending.exact_generation.is_some_and(|generation| {
            state.next_exact_timestamp.is_some_and(|exact| exact.generation == generation)
        }) {
            state.next_exact_timestamp = None;
        }
        if let Some(next_offset) = pending.next_offset
            && state.offset_reset_generation == pending.offset_reset_generation
        {
            let concurrent_offset = state.offset.saturating_sub(pending.prepared_offset);
            state.offset = next_offset.saturating_add(concurrent_offset);
        }
        if state.offset_reset_generation == pending.offset_reset_generation {
            state.time_increase = state.time_increase.saturating_sub(pending.time_increase);
            state.last_timestamp = pending.timestamp;
            state.allow_equal_once = false;
            state.logical_next = false;
        }
    }

    /// Returns the current timestamp and updates the underlying offset and interval accordingly
    pub fn next_timestamp(&self) -> u64 {
        let pending = self.prepare_next_timestamp(false);
        self.commit_next_timestamp(pending);
        pending.timestamp
    }

    /// Returns `now + offset` without the next-block monotonicity floor.
    pub(crate) fn current_wall_timestamp(&self) -> u64 {
        let current = self.clock.duration_since_unix_epoch().as_secs() as i128;
        current.saturating_add(self.state.read().offset) as u64
    }

    /// Returns the current timestamp for a call that does _not_ update the value
    pub fn current_call_timestamp(&self) -> u64 {
        self.prepare_next_timestamp(false).timestamp
    }
}

/// Returns the `Utc` datetime for the given seconds since unix epoch
pub fn utc_from_secs(secs: u64) -> DateTime<Utc> {
    i64::try_from(secs)
        .ok()
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Returns the current duration since unix epoch.
pub fn duration_since_unix_epoch() -> Duration {
    let now = SystemTime::now();
    now.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_else(|err| panic!("Current time {now:?} is invalid: {err:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeConfig, spawn};
    use alloy_consensus::BlockHeader;
    use alloy_primitives::U256;

    #[derive(Debug)]
    struct ManualClock(Arc<RwLock<Duration>>);

    impl ClockSource for ManualClock {
        fn duration_since_unix_epoch(&self) -> Duration {
            *self.0.read()
        }
    }

    #[tokio::test]
    async fn injected_clock_drives_genesis_and_mining() {
        let now = Arc::new(RwLock::new(Duration::from_secs(1_800_000_000)));
        let config = NodeConfig::test().with_clock(ManualClock(now.clone()));
        let start = config.get_genesis_timestamp();
        assert_eq!(start, now.read().as_secs());
        let (api, _handle) = spawn(config).await;
        *now.write() += Duration::from_secs(30);
        api.backend.mine_block(Vec::new()).await.unwrap();
        assert_eq!(api.backend.evm_env().read().block_env.timestamp, U256::from(start + 30));
    }

    // Time spent mining a run of blocks with an interval does not widen the gaps between them.
    #[tokio::test]
    async fn mine_interval_ignores_elapsed_time() {
        #[derive(Debug)]
        struct TickingClock(Arc<RwLock<Duration>>);

        impl ClockSource for TickingClock {
            fn duration_since_unix_epoch(&self) -> Duration {
                let mut now = self.0.write();
                *now += Duration::from_secs(1);
                *now
            }
        }

        // A persistent block timestamp interval adds to each gap.
        for (persistent_interval, gap) in [(None, 12), (Some(5), 17)] {
            let now = Arc::new(RwLock::new(Duration::from_secs(1_800_000_000)));
            let (api, _handle) = spawn(NodeConfig::test().with_clock(TickingClock(now))).await;
            if let Some(interval) = persistent_interval {
                api.backend.time().set_block_timestamp_interval(interval);
            }
            api.anvil_mine(Some(U256::from(4)), Some(U256::from(12))).await.unwrap();
            let timestamps = (1..=4)
                .map(|number| api.backend.get_block(number).unwrap().header.timestamp())
                .collect::<Vec<_>>();
            let gaps = timestamps.windows(2).map(|pair| pair[1] - pair[0]).collect::<Vec<_>>();
            assert_eq!(gaps, [gap; 3], "{timestamps:?}");
        }
    }

    // A logical increase ignores wall-clock progress but keeps a concurrent explicit increase, an
    // exact timestamp, and the Base schedule's whole-second carry.
    #[test]
    fn logical_time_increase_keeps_other_controls() {
        let now = Arc::new(RwLock::new(Duration::from_secs(1_000)));
        let time = TimeManager::with_clock(1_000, Arc::new(ManualClock(now.clone())));

        time.apply_logical_time_increase(12);
        *now.write() += Duration::from_secs(5);
        assert_eq!(time.next_timestamp(), 1_012);

        // RPCs that land while the previous block of the run is mining.
        time.increase_time(3);
        time.apply_logical_time_increase(12);
        assert_eq!(time.next_timestamp(), 1_027);

        time.set_next_block_timestamp(2_000).unwrap();
        time.apply_logical_time_increase(12);
        assert_eq!(time.next_timestamp(), 2_000);

        time.apply_logical_time_increase(12);
        assert_eq!(time.prepare_next_timestamp_with_increment(1, 0).timestamp, 2_013);
    }

    #[test]
    fn out_of_range_block_time_saturates() {
        assert_eq!(utc_from_secs(u64::MAX), DateTime::<Utc>::MAX_UTC);
    }

    #[ephyra::test]
    fn utc_block_time_matches_unsigned_seconds(seconds: u64) {
        let max = DateTime::<Utc>::MAX_UTC.timestamp() as u64;
        assert_eq!(utc_from_secs(seconds).timestamp(), seconds.min(max) as i64);
    }

    #[ephyra::test]
    fn mining_consumes_exact_time_once(start: u64, steps: Vec<(u64, Option<u64>)>) {
        let time = TimeManager::new(start);
        let mut head = start;
        for (interval, override_delta) in steps {
            time.set_block_timestamp_interval(interval);
            if let Some(delta) = override_delta {
                time.set_next_block_timestamp(head.saturating_add(delta)).unwrap();
            }
            head = head.saturating_add(override_delta.unwrap_or(interval));
            assert_eq!(time.current_call_timestamp(), head);
            assert_eq!(time.next_timestamp(), head);
            assert_eq!(time.current_call_timestamp(), head.saturating_add(interval));
        }
    }

    #[test]
    fn candidate_consumes_only_its_timestamp_override() {
        let time = TimeManager::new(1);
        time.set_next_block_timestamp(100).unwrap();
        let pending = time.prepare_next_timestamp(false);

        time.set_next_block_timestamp(100).unwrap();
        time.commit_next_timestamp(pending);

        let state = time.state.read();
        assert_eq!(state.last_timestamp, 100);
        assert_eq!(state.next_exact_timestamp.unwrap().timestamp, 100);
    }

    #[test]
    fn candidate_commit_preserves_concurrent_time_increase() {
        let time = TimeManager::new(1);
        time.set_next_block_timestamp(100).unwrap();
        let pending = time.prepare_next_timestamp(false);

        time.increase_time(10);
        time.commit_next_timestamp(pending);

        let state = time.state.read();
        assert_eq!(state.last_timestamp, 100);
        assert_eq!(state.offset, pending.next_offset.unwrap() + 10);
    }

    #[test]
    fn candidate_commit_preserves_concurrent_time_reset() {
        let time = TimeManager::new(1);
        time.set_next_block_timestamp(100).unwrap();
        let pending = time.prepare_next_timestamp(false);

        time.reset(1_000);
        let reset_offset = time.offset();
        time.commit_next_timestamp(pending);

        let state = time.state.read();
        assert_eq!(state.last_timestamp, 1_000);
        assert_eq!(state.offset, reset_offset);
    }

    #[test]
    fn failed_temporary_increase_preserves_concurrent_time_reset() {
        let time = TimeManager::new(1);
        let pending = time.apply_time_increase(60);

        time.reset(1_000);
        let reset_offset = time.offset();
        time.revert_time_increase(pending);

        assert_eq!(time.offset(), reset_offset);
    }

    #[test]
    fn default_path_timestamps_strictly_increase() {
        let state = TimeState { last_timestamp: 1_000, ..Default::default() };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 999, false).0, 1_001);
        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, false).0, 1_001);
        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_002, false).0, 1_002);
    }

    #[test]
    fn allow_equal_timestamps_reuses_parent_within_second() {
        let state =
            TimeState { last_timestamp: 1_000, allow_equal_timestamps: true, ..Default::default() };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 999, false).0, 1_000);
        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, false).0, 1_000);
        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_002, false).0, 1_002);

        let state = TimeState { time_increase: 10, ..state };
        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, false).0, 1_010);
    }

    #[test]
    fn default_path_advances_after_time_increase() {
        let state = TimeState { offset: 10_000, last_timestamp: 11_000, ..Default::default() };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, false).0, 11_001);
    }

    #[test]
    fn default_path_preserves_time_increase_after_burst() {
        // A burst within one wall-clock second leaves `last_timestamp` ahead of wall time.
        let state = TimeState {
            offset: 10,
            last_timestamp: 1_099,
            time_increase: 10,
            ..Default::default()
        };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, false).0, 1_109);
    }

    #[test]
    fn burst_then_increase_time_keeps_full_increase() {
        let time = TimeManager::new(1_000);
        for _ in 0..100 {
            time.next_timestamp();
        }
        let last = time.next_timestamp();

        let _ = time.apply_time_increase(10);
        assert_eq!(time.next_timestamp(), last + 10);
        // the increase is consumed: a plain block advances by one second again
        assert_eq!(time.next_timestamp(), last + 11);
    }

    #[test]
    fn wall_timestamp_has_no_next_block_floor() {
        let time = TimeManager::new(1_000);
        time.state.write().last_timestamp = 5_000;

        assert_eq!(time.current_call_timestamp(), 5_001);
        assert!(time.current_wall_timestamp() < 1_100);
    }

    #[test]
    fn explicit_zero_interval_honours_pending_time_increase() {
        let state = TimeState { last_timestamp: 1_000, time_increase: 3_600, ..Default::default() };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_001, true).0, 4_600);
    }

    #[test]
    fn explicit_zero_interval_allows_equal_timestamp() {
        let state = TimeState { last_timestamp: 1_000, ..Default::default() };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, true).0, 1_000);
        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, false).0, 1_001);
    }

    #[test]
    fn explicit_zero_interval_keeps_wall_clock_progress() {
        let state = TimeState { last_timestamp: 1_000, ..Default::default() };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_002, true).0, 1_002);
    }

    #[test]
    fn explicit_zero_interval_keeps_persistent_interval() {
        let state = TimeState { last_timestamp: 1_000, interval: Some(12), ..Default::default() };

        assert_eq!(TimeManager::compute_next_timestamp(&state, 1_000, true).0, 1_012);
    }

    #[test]
    fn interval_honours_time_increase() {
        let time = TimeManager::new(1_000);
        time.set_block_timestamp_interval(10);
        let last = time.next_timestamp();

        time.increase_time(3_600);
        assert_eq!(time.next_timestamp(), last + 3_610);
        assert_eq!(time.next_timestamp(), last + 3_620);

        // The increase was already applied, so removing the interval does not apply it again.
        time.remove_block_timestamp_interval();
        assert_eq!(time.next_timestamp(), last + 3_621);
    }

    #[test]
    fn zero_interval_still_allows_equal_timestamps() {
        let time = TimeManager::new(1_000);
        time.set_block_timestamp_interval(0);
        assert_eq!(time.next_timestamp(), 1_000);
    }

    #[test]
    fn set_time_mines_next_block_at_that_time() {
        let time = TimeManager::new(1_000);
        time.set_time(5_000);
        // Keep the wall clock behind the set time so a second tick cannot hide the floor.
        time.state.write().offset -= 100;
        let snapshot = time.snapshot();

        assert_eq!(time.next_timestamp(), 5_000);
        assert_eq!(time.next_timestamp(), 5_001);

        // Reverting to a snapshot taken after `evm_setTime` restores the one-shot allowance.
        time.restore(snapshot);
        assert_eq!(time.next_timestamp(), 5_000);
        assert_eq!(time.next_timestamp(), 5_001);
    }

    #[test]
    fn exact_next_timestamp_may_equal_last() {
        let time = TimeManager::new(1_000);
        time.set_next_block_timestamp(1_000).unwrap();
        assert_eq!(time.next_timestamp(), 1_000);
        assert!(time.next_timestamp() > 1_000);
    }

    #[test]
    fn logical_clock_ignores_wall_time_and_preserves_explicit_controls() {
        let time = TimeManager::new(100);
        // Move the wall-clock fallback without issuing an explicit time increase.
        time.state.write().offset += 1_000;
        assert!(time.current_call_timestamp() >= 1_100);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 100).timestamp, 100);

        time.increase_time(10);
        let pending = time.prepare_next_timestamp_with_increment(0, 100);
        assert_eq!(pending.timestamp, 110);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 100).timestamp, 110);
        time.increase_time(7);
        time.commit_next_timestamp(pending);
        let pending = time.prepare_next_timestamp_with_increment(1, 111);
        assert_eq!(pending.timestamp, 118);
        time.commit_next_timestamp(pending);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 118).timestamp, 118);

        time.set_block_timestamp_interval(2);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 118).timestamp, 120);
        time.set_next_block_timestamp(200).unwrap();
        let pending = time.prepare_next_timestamp_with_increment(0, 118);
        assert_eq!(pending.timestamp, 200);
        time.set_next_block_timestamp(300).unwrap();
        time.commit_next_timestamp(pending);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 200).timestamp, 300);
    }

    #[test]
    fn logical_clock_restores_pending_increases_and_absolute_resets() {
        let time = TimeManager::new(100);
        time.set_time(500);
        time.increase_time(10);
        let snapshot = time.snapshot();
        time.commit_next_timestamp(time.prepare_next_timestamp_with_increment(0, 100));
        time.restore(snapshot);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 100).timestamp, 510);

        let pending = time.prepare_next_timestamp_with_increment(0, 100);
        time.set_time(1_000);
        time.increase_time(20);
        time.commit_next_timestamp(pending);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 510).timestamp, 1_020);
    }

    #[test]
    fn logical_clock_reverts_failed_manual_time_increase() {
        let time = TimeManager::new(100);
        let increase = time.apply_time_increase(60);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 100).timestamp, 160);
        time.revert_time_increase(increase);
        assert_eq!(time.prepare_next_timestamp_with_increment(0, 100).timestamp, 100);
        time.set_next_block_timestamp(100).unwrap();
        assert_eq!(time.prepare_next_timestamp_with_increment(1, 101).timestamp, 101);
    }
}
