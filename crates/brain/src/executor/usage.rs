//! Telling how much the computer is used, and what that decides: in normal
//! use the model is asked again, for no reason but the time, only when the
//! computer has been used since the last time.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aituner_platform::{CpuUsage, CpuUtilisation};
use aituner_schema::{TestMode, WaitReason};

use super::Executor;
use crate::clock::Clock;
use crate::pace::USE_TABLE;

/// Busy time adds up here while the brain waits, in stretches the table of
/// use sets.
pub(super) struct UseMeter {
    /// `None` where it cannot be told how much the computer is used.
    source: Option<Arc<dyn CpuUsage>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// When the source was last read, if what it says next covers the time
    /// since then.
    since_ms: Option<u64>,
    /// The latest reading failed.
    failing: bool,
    /// Busy time since the last consultation.
    busy_ms: u64,
    /// Time since the last consultation that was read at all.
    read_ms: u64,
    /// Readings in a row that failed.
    failed_in_a_row: u32,
}

/// What was added up, to say what part of it falls in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Counted {
    busy_ms: u64,
    read_ms: u64,
}

impl Counted {
    /// Busy time since `earlier`, in milliseconds.
    pub(super) fn busy_ms_since(self, earlier: Counted) -> u64 {
        self.busy_ms.saturating_sub(earlier.busy_ms)
    }

    /// Busy minutes since `earlier`, to the nearest minute; `None` when
    /// nothing in between could be read.
    pub(super) fn busy_minutes_since(self, earlier: Counted) -> Option<u32> {
        let read = self.read_ms.saturating_sub(earlier.read_ms);
        let busy = self.busy_ms.saturating_sub(earlier.busy_ms);
        (read > 0).then(|| u32::try_from(busy.saturating_add(30_000) / 60_000).unwrap_or(u32::MAX))
    }
}

/// Whether a stretch counts as use.
fn is_busy(reading: &CpuUtilisation) -> bool {
    // A little over, so that exactly the percent asked for counts.
    let percent = |share: f64| share * 100.0 + 1e-6;
    percent(reading.whole) >= f64::from(USE_TABLE.whole_cpu_percent)
        || percent(reading.busiest) >= f64::from(USE_TABLE.one_cpu_percent)
}

impl UseMeter {
    pub(super) fn new(source: Option<Arc<dyn CpuUsage>>) -> Self {
        Self {
            source,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether use can be told now: there is a source and it can be read.
    /// A computer whose use cannot be told is not an unused one.
    pub(super) fn measurable(&self) -> bool {
        self.source.is_some() && !self.state().failing
    }

    /// Whether the source cannot be read for good: there is none, or its
    /// latest readings failed several times in a row. One failed reading is
    /// no proof.
    pub(super) fn unreadable(&self) -> bool {
        self.source.is_none()
            || self.state().failed_in_a_row >= USE_TABLE.unreadable_after_failed_reads
    }

    pub(super) fn busy_ms(&self) -> u64 {
        self.state().busy_ms
    }

    pub(super) fn counted(&self) -> Counted {
        let state = self.state();
        Counted {
            busy_ms: state.busy_ms,
            read_ms: state.read_ms,
        }
    }

    /// Starts counting anew: a consultation was made.
    pub(super) fn forget(&self) {
        let mut state = self.state();
        state.busy_ms = 0;
        state.read_ms = 0;
    }

    /// Reads the source at `now`, which is the end of a stretch that began
    /// when the source was read before, or only marks where the next stretch
    /// begins.
    fn read(&self, now: u64, counts: bool) {
        let Some(source) = &self.source else { return };
        let reading = source.since_last_reading();
        let mut state = self.state();
        let began = state.since_ms.replace(now);
        match reading {
            Err(e) => {
                if !state.failing {
                    eprintln!("brain: cannot tell how much the computer is used: {e}");
                }
                state.failing = true;
                state.failed_in_a_row = state.failed_in_a_row.saturating_add(1);
                state.since_ms = None;
            }
            Ok(None) => {
                state.failing = false;
                state.failed_in_a_row = 0;
            }
            Ok(Some(reading)) => {
                state.failing = false;
                state.failed_in_a_row = 0;
                let Some(began) = began.filter(|_| counts) else {
                    return;
                };
                let stretch = now.saturating_sub(began);
                // A stretch much longer than was waited for: the computer
                // was asleep, or the brain was elsewhere. What it shows is
                // not the use of any stretch of known length.
                if stretch > USE_TABLE.longest_gap_seconds * 1000 {
                    return;
                }
                state.read_ms = state.read_ms.saturating_add(stretch);
                if is_busy(&reading) {
                    state.busy_ms = state.busy_ms.saturating_add(stretch);
                }
            }
        }
    }

    /// Whether there is a source of use at all.
    pub(super) fn has_source(&self) -> bool {
        self.source.is_some()
    }

    /// Marks where the next stretch begins. What went before is left out.
    fn begin(&self, clock: &dyn Clock) {
        self.read(clock.now_unix_ms(), false);
    }

    /// Reads the use of the stretch that ends now.
    fn end(&self, clock: &dyn Clock) {
        self.read(clock.now_unix_ms(), true);
    }

    /// Sleeps for `delay` in stretches, counting the use of each. How long
    /// the wait is does not depend on the wall clock, which may be set back
    /// or forward meanwhile: it is the sum of the sleeps. The wall clock only
    /// measures the stretches, to leave out one that held a sleep of the
    /// computer.
    /// With `wake_at_ms`, it ends as soon as that much busy time has come
    /// together, and says so.
    async fn sleep_in_stretches(
        &self,
        clock: &dyn Clock,
        delay: Duration,
        wake_at_ms: Option<u64>,
    ) -> bool {
        let period = Duration::from_secs(USE_TABLE.sample_seconds);
        let mut left = delay;
        loop {
            let slice = left.min(period);
            clock.sleep(slice).await;
            left -= slice;
            self.end(clock);
            if wake_at_ms.is_some_and(|need| self.busy_ms() >= need) {
                return true;
            }
            if left.is_zero() {
                return false;
            }
        }
    }

    /// Waits for `delay`, counting the use of the computer meanwhile.
    /// Whatever went before this is left out: only the time spent here is
    /// counted.
    pub(super) async fn sleep(&self, clock: &dyn Clock, delay: Duration) {
        self.begin(clock);
        self.sleep_in_stretches(clock, delay, None).await;
    }

    /// [`UseMeter::sleep`], which ends early, with `true`, as soon as
    /// `wake_at_ms` of busy time have come together since the last
    /// consultation.
    pub(super) async fn sleep_until_used(
        &self,
        clock: &dyn Clock,
        delay: Duration,
        wake_at_ms: u64,
    ) -> bool {
        self.begin(clock);
        self.sleep_in_stretches(clock, delay, Some(wake_at_ms))
            .await
    }

    /// Sees `run`, which watches the computer for `duration` without a load
    /// of ours, to its end, counting the use of the computer meanwhile. Gives
    /// what it came to and the busy minutes of it, `None` where nothing could
    /// be read. A run with a load, or without a source of use, is only run.
    pub(super) async fn during<T>(
        &self,
        clock: &dyn Clock,
        load: bool,
        duration: Duration,
        run: impl Future<Output = T>,
    ) -> (T, Option<u32>) {
        if load || !self.has_source() {
            return (run.await, None);
        }
        let before = self.counted();
        self.begin(clock);
        let sampling = self.sleep_in_stretches(clock, duration, None);
        tokio::pin!(run, sampling);
        let mut sampled = false;
        let out = loop {
            tokio::select! {
                biased;
                out = &mut run => break out,
                _ = &mut sampling, if !sampled => sampled = true,
            }
        };
        // The stretch that was under way when the run ended.
        self.end(clock);
        (out, self.counted().busy_minutes_since(before))
    }
}

impl Executor {
    /// Waits for `delay` or until a command comes, counting the use of the
    /// computer meanwhile.
    pub(super) async fn sleep(&mut self, delay: Duration) {
        let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
        self.inbox
            .unless_command(meter.sleep(clock.as_ref(), delay))
            .await;
    }

    /// Like [`Executor::sleep`], but while a consultation waits for use it
    /// ends as soon as the use is there. `true` then.
    pub(super) async fn sleep_held(&mut self, delay: Duration) -> bool {
        let Some(need) = self.wake_for_use() else {
            self.sleep(delay).await;
            return false;
        };
        let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
        self.inbox
            .unless_command(meter.sleep_until_used(clock.as_ref(), delay, need))
            .await
            .unwrap_or(false)
    }

    /// The busy time that ends the wait of a consultation that is held for
    /// lack of use; `None` when none is.
    pub(super) fn wake_for_use(&self) -> Option<u64> {
        (self.deferred_waits() || self.held_for_use())
            .then(|| u64::from(USE_TABLE.busy_minutes_needed) * 60_000)
    }

    /// Why the brain waits when it is for use: a trial that was put off waits
    /// to be tried again, which says more than a consultation that waits.
    pub(super) fn use_wait_reason(&self) -> Option<WaitReason> {
        if self.deferred_waits() {
            Some(WaitReason::TrialNeedsUse)
        } else if self.held_for_use() {
            Some(WaitReason::NotEnoughUse)
        } else {
            None
        }
    }

    /// Whether a trial that was put off waits for the computer to be used.
    pub(super) fn deferred_waits(&self) -> bool {
        self.session.as_ref().is_some_and(|s| {
            !s.user_stopped && s.test_mode == TestMode::NormalUse && s.deferred_trial.is_some()
        })
    }

    /// Whether the computer is used enough to ask the model about it again:
    /// at all times but in normal use, where only a phase of the CPU and
    /// where use can be told ask for it. Evidence of use is the use that has
    /// come together since the last consultation.
    fn use_allows_a_consultation(&self) -> bool {
        let Some(session) = &self.session else {
            return true;
        };
        if session.test_mode != TestMode::NormalUse
            || !self.use_meter.measurable()
            || self.only_gpu_knobs()
        {
            return true;
        }
        self.use_meter.busy_ms() >= u64::from(USE_TABLE.busy_minutes_needed) * 60_000
    }

    /// Whether the knobs the work is on are all of the GPU, which the use of
    /// the CPU says nothing about: the current phase, or every phase of the
    /// plan once all are done.
    pub(super) fn only_gpu_knobs(&self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let Some(plan) = &session.plan else {
            return false;
        };
        let knobs: Vec<_> = match plan.phases.get(session.phase_index) {
            Some(phase) => phase.knobs.iter().collect(),
            None => plan.phases.iter().flat_map(|p| &p.knobs).collect(),
        };
        !knobs.is_empty() && knobs.iter().all(|knob| knob.as_str().starts_with("gpu."))
    }

    /// Whether the consultation the time asks for is to be made now: it is
    /// due, and there is use to tell it about.
    pub(super) fn consult_wanted(&self) -> bool {
        self.consult_due() && self.use_allows_a_consultation()
    }

    /// Whether the consultation the time asks for is due but waits for the
    /// computer to be used.
    pub(super) fn held_for_use(&self) -> bool {
        self.consult_due() && !self.use_allows_a_consultation()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use aituner_platform::PlatformError;

    use super::*;
    use crate::clock::ManualClock;

    /// A source that answers what it is told to, in order, and then that
    /// nothing changed; `jump` moves the clock during a reading.
    struct Scripted {
        answers: Mutex<VecDeque<Result<Option<CpuUtilisation>, PlatformError>>>,
        clock: ManualClock,
        jump: Mutex<VecDeque<Duration>>,
    }

    impl Scripted {
        fn new(
            clock: &ManualClock,
            answers: Vec<Result<Option<CpuUtilisation>, PlatformError>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                clock: clock.clone(),
                jump: Mutex::new(VecDeque::new()),
            })
        }
    }

    impl CpuUsage for Scripted {
        fn since_last_reading(&self) -> Result<Option<CpuUtilisation>, PlatformError> {
            if let Some(jump) = self.jump.lock().unwrap().pop_front() {
                self.clock.advance(jump);
            }
            self.answers.lock().unwrap().pop_front().unwrap_or(Ok(None))
        }
    }

    fn reading(whole: f64, busiest: f64) -> Result<Option<CpuUtilisation>, PlatformError> {
        Ok(Some(CpuUtilisation {
            whole,
            busiest,
            cpus: std::collections::BTreeMap::new(),
        }))
    }

    /// A clock whose wall time is moved by hand while it sleeps, and that
    /// counts how long it was asked to sleep: the monotonic time of a wait.
    struct Wall {
        now: std::sync::atomic::AtomicI64,
        slept: Mutex<Duration>,
        /// Moves the wall time by this much after the first slice.
        jump_after_first: Mutex<Option<i64>>,
    }

    impl Wall {
        fn new(jump_ms: i64) -> Self {
            Self {
                now: std::sync::atomic::AtomicI64::new(1_000_000_000),
                slept: Mutex::new(Duration::ZERO),
                jump_after_first: Mutex::new(Some(jump_ms)),
            }
        }
    }

    impl Clock for Wall {
        fn now_unix_ms(&self) -> u64 {
            u64::try_from(self.now.load(std::sync::atomic::Ordering::SeqCst)).unwrap()
        }

        fn sleep(&self, d: Duration) -> aituner_ai::BoxFuture<'_, ()> {
            Box::pin(async move {
                *self.slept.lock().unwrap() += d;
                let moved = i64::try_from(d.as_millis()).unwrap();
                self.now
                    .fetch_add(moved, std::sync::atomic::Ordering::SeqCst);
                if let Some(jump) = self.jump_after_first.lock().unwrap().take() {
                    self.now
                        .fetch_add(jump, std::sync::atomic::Ordering::SeqCst);
                }
                tokio::task::yield_now().await;
            })
        }
    }

    #[tokio::test]
    async fn a_wait_does_not_depend_on_the_wall_clock() {
        // The wall clock is set back three hours, and forward three hours,
        // during an hour of waiting: the wait is still an hour of sleeping.
        for jump in [-3 * 3_600_000, 3 * 3_600_000] {
            for with_source in [false, true] {
                let clock = Wall::new(jump);
                let source: Option<Arc<dyn CpuUsage>> = with_source.then(|| {
                    let manual = ManualClock::new(0);
                    Scripted::new(&manual, vec![Ok(None); 70]) as Arc<dyn CpuUsage>
                });
                let meter = UseMeter::new(source);
                meter.sleep(&clock, 60 * MINUTE).await;
                assert_eq!(
                    *clock.slept.lock().unwrap(),
                    60 * MINUTE,
                    "jump {jump} ms, source {with_source}"
                );
            }
        }
    }

    const MINUTE: Duration = Duration::from_secs(60);

    /// Waits one minute on a meter over `source`, after the first reading
    /// that only marks where it begins.
    async fn one_minute(answer: Result<Option<CpuUtilisation>, PlatformError>) -> UseMeter {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Ok(None), answer]);
        let meter = UseMeter::new(Some(source));
        meter.sleep(&clock, MINUTE).await;
        meter
    }

    #[tokio::test]
    async fn a_stretch_is_busy_at_thirty_percent_of_all_or_eighty_of_one_cpu() {
        for (whole, busiest, busy) in [
            (0.30, 0.1, true),
            (0.29, 0.1, false),
            (0.05, 0.80, true),
            (0.05, 0.79, false),
            (1.0, 1.0, true),
            (0.0, 0.0, false),
        ] {
            let meter = one_minute(reading(whole, busiest)).await;
            let expected = if busy { 60_000 } else { 0 };
            assert_eq!(meter.busy_ms(), expected, "{whole} {busiest}");
            assert!(meter.measurable());
        }
    }

    #[tokio::test]
    async fn the_time_of_the_wait_is_what_is_counted() {
        // Ten minutes of waiting in stretches: busy for every other one.
        let clock = ManualClock::new(1_000_000);
        let mut answers = vec![Ok(None)];
        for n in 0..10 {
            answers.push(if n % 2 == 0 {
                reading(0.9, 0.9)
            } else {
                reading(0.0, 0.0)
            });
        }
        let meter = UseMeter::new(Some(Scripted::new(&clock, answers)));
        meter.sleep(&clock, 10 * MINUTE).await;
        assert_eq!(meter.busy_ms(), 5 * 60_000);
        assert_eq!(clock.now_unix_ms(), 1_000_000 + 10 * 60_000);
        // A wait shorter than a stretch is one stretch.
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Ok(None), reading(0.9, 0.9)]);
        let meter = UseMeter::new(Some(source));
        meter.sleep(&clock, Duration::from_secs(20)).await;
        assert_eq!(meter.busy_ms(), 20_000);
    }

    #[tokio::test]
    async fn sleep_of_the_computer_is_not_counted() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Ok(None), reading(0.9, 0.9), reading(0.9, 0.9)]);
        // The computer slept for three hours during the second stretch.
        source
            .jump
            .lock()
            .unwrap()
            .extend([Duration::ZERO, Duration::from_secs(3 * 3600)]);
        let meter = UseMeter::new(Some(source));
        meter.sleep(&clock, 2 * MINUTE).await;
        // The first stretch counts, the one that held the sleep does not.
        assert_eq!(meter.busy_ms(), 60_000);
    }

    #[tokio::test]
    async fn what_happened_before_the_wait_is_not_counted_in_it() {
        // Two waits with a load of the brain's own in between, which the
        // source sees as 100 percent: only the first reading of a wait is
        // taken for where it begins, and says nothing about the time.
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading(0.0, 0.0),
                // The first reading of the second wait covers the load.
                reading(1.0, 1.0),
                reading(0.0, 0.0),
            ],
        );
        let meter = UseMeter::new(Some(source));
        meter.sleep(&clock, MINUTE).await;
        clock.advance(10 * MINUTE);
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.busy_ms(), 0);
    }

    #[tokio::test]
    async fn one_failed_reading_is_no_proof_that_a_source_cannot_be_read() {
        let clock = ManualClock::new(1_000_000);
        let failed = || Err(PlatformError::Io("no".into()));
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                failed(),
                // One in a row, then a good reading: not unreadable.
                reading(0.0, 0.0),
                failed(),
                failed(),
                failed(),
            ],
        );
        let meter = UseMeter::new(Some(source));
        meter.sleep(&clock, MINUTE).await;
        assert!(!meter.measurable());
        assert!(!meter.unreadable());
        meter.sleep(&clock, MINUTE).await;
        assert!(!meter.unreadable());
        // Three in a row are.
        meter.sleep(&clock, MINUTE).await;
        assert!(meter.unreadable());
        // And no source at all cannot be read either.
        assert!(UseMeter::new(None).unreadable());
    }

    #[tokio::test]
    async fn a_run_with_a_load_of_ours_is_no_use_and_the_next_wait_does_not_see_it() {
        // The source sees the load as a computer in full use, for as long as
        // the run takes. None of it is counted, and the first reading of the
        // wait that follows, which covers the load, only marks its start.
        let clock = ManualClock::new(1_000_000);
        // The first reading of the wait is the one that covers the load.
        let source = Scripted::new(&clock, vec![reading(1.0, 1.0), reading(0.0, 0.0)]);
        let meter = UseMeter::new(Some(source));
        let before = meter.counted();
        let (seen, busy) = meter
            .during(&clock, true, 5 * MINUTE, async {
                clock.advance(5 * MINUTE);
                7
            })
            .await;
        assert_eq!((seen, busy), (7, None));
        assert_eq!(meter.counted(), before);
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.busy_ms(), 0);
    }

    #[tokio::test]
    async fn a_source_that_cannot_be_read_is_not_an_unused_computer() {
        let meter = one_minute(Err(PlatformError::Io("no".into()))).await;
        assert!(!meter.measurable());
        assert_eq!(meter.busy_ms(), 0);
        // Without any source it cannot be told either.
        let none = UseMeter::new(None);
        assert!(!none.measurable());
        // And it is read again later.
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Err(PlatformError::Io("no".into())), Ok(None)]);
        let meter = UseMeter::new(Some(source));
        meter.sleep(&clock, MINUTE).await;
        assert!(meter.measurable());
    }

    #[tokio::test]
    async fn busy_minutes_of_a_stretch_say_nothing_when_none_of_it_was_read() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading(0.9, 0.9),
                reading(0.9, 0.9),
                reading(0.0, 0.0),
            ],
        );
        let meter = UseMeter::new(Some(source));
        let before = meter.counted();
        meter.sleep(&clock, 3 * MINUTE).await;
        assert_eq!(meter.counted().busy_minutes_since(before), Some(2));
        let after = meter.counted();
        // Nothing read since.
        assert_eq!(meter.counted().busy_minutes_since(after), None);
        meter.forget();
        assert_eq!(meter.busy_ms(), 0);
    }
}
