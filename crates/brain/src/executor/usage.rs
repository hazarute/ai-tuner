//! Telling how much the computer is used, and what that decides: in normal
//! use the model is asked again, for no reason but the time, only when the
//! computer has been used since the last time.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aituner_platform::{CpuUsage, CpuUtilisation, PhysicalCore};
use aituner_schema::{TestMode, WaitReason};

use super::Executor;
use super::slot::Start;
use crate::clock::Clock;
use crate::idle_gate::IdleGate;
use crate::pace::USE_TABLE;

/// Waits until `gate` reports the user is away, or never if there is no gate.
pub(super) async fn idle_or_never(gate: Option<Arc<IdleGate>>) {
    match gate {
        Some(gate) => gate.wait_idle().await,
        None => std::future::pending().await,
    }
}

/// Busy time adds up here while the brain waits, in stretches the table of
/// use sets.
pub(super) struct UseMeter {
    /// `None` where it cannot be told how much the computer is used.
    source: Option<Arc<dyn CpuUsage>>,
    /// Logical CPU number to physical core index.
    cpu_to_core: BTreeMap<u32, u32>,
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
    /// Busy time per physical core since the last consultation.
    core_busy_ms: BTreeMap<u32, u64>,
    /// Time since the last consultation that was read at all.
    read_ms: u64,
    /// Readings in a row that failed.
    failed_in_a_row: u32,
    /// Whether the latest reading with figures carried per-CPU shares.
    /// `None` until such a reading has been seen.
    has_cpu_shares: Option<bool>,
}

/// What was added up, to say what part of it falls in between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Counted {
    busy_ms: u64,
    read_ms: u64,
    core_busy_ms: BTreeMap<u32, u64>,
}

impl Counted {
    /// Busy time since `earlier`, in milliseconds.
    pub(super) fn busy_ms_since(&self, earlier: &Counted) -> u64 {
        self.busy_ms.saturating_sub(earlier.busy_ms)
    }

    /// Busy minutes since `earlier`, to the nearest minute; `None` when
    /// nothing in between could be read.
    pub(super) fn busy_minutes_since(&self, earlier: &Counted) -> Option<u32> {
        let read = self.read_ms.saturating_sub(earlier.read_ms);
        let busy = self.busy_ms.saturating_sub(earlier.busy_ms);
        (read > 0).then(|| u32::try_from(busy.saturating_add(30_000) / 60_000).unwrap_or(u32::MAX))
    }

    /// Busy time of physical `core` since `earlier`, in milliseconds.
    pub(super) fn core_busy_ms_since(&self, earlier: &Counted, core: u32) -> u64 {
        let now = self.core_busy_ms.get(&core).copied().unwrap_or(0);
        let then = earlier.core_busy_ms.get(&core).copied().unwrap_or(0);
        now.saturating_sub(then)
    }

    /// Busy minutes of physical `core` since `earlier`, to the nearest
    /// minute; `None` when nothing in between could be read.
    pub(super) fn core_busy_minutes_since(&self, earlier: &Counted, core: u32) -> Option<u32> {
        let read = self.read_ms.saturating_sub(earlier.read_ms);
        let busy = self.core_busy_ms_since(earlier, core);
        (read > 0).then(|| u32::try_from(busy.saturating_add(30_000) / 60_000).unwrap_or(u32::MAX))
    }
}

/// Condition that ends a wait for use early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Wake {
    Whole(u64),
    Cores { cores: Vec<u32>, ms: u64 },
    CoresAndWhole { cores: Vec<u32>, ms: u64 },
    WholeOrPerCore(u64),
}

/// Whether a stretch counts as use.
fn is_busy(reading: &CpuUtilisation) -> bool {
    // A little over, so that exactly the percent asked for counts.
    let percent = |share: f64| share * 100.0 + 1e-6;
    percent(reading.whole) >= f64::from(USE_TABLE.whole_cpu_percent)
        || percent(reading.busiest) >= f64::from(USE_TABLE.one_cpu_percent)
}

/// Use counted while a run lasted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Spent {
    pub(super) busy_minutes: Option<u32>,
    pub(super) core_minutes: Vec<(u32, u32)>,
}

impl Wake {
    fn reached(&self, meter: &UseMeter) -> bool {
        match self {
            Wake::Whole(ms) => meter.busy_ms() >= *ms,
            Wake::Cores { cores, ms } => {
                !cores.is_empty() && cores.iter().all(|&core| meter.core_busy_ms(core) >= *ms)
            }
            Wake::CoresAndWhole { cores, ms } => {
                !cores.is_empty()
                    && meter.busy_ms() >= *ms
                    && cores.iter().all(|&core| meter.core_busy_ms(core) >= *ms)
            }
            Wake::WholeOrPerCore(ms) => meter.busy_ms() >= *ms || meter.per_core_measurable(),
        }
    }
}

impl UseMeter {
    pub(super) fn new(source: Option<Arc<dyn CpuUsage>>) -> Self {
        Self {
            source,
            cpu_to_core: BTreeMap::new(),
            state: Mutex::new(State::default()),
        }
    }

    /// Associates logical CPUs with their physical core indices.
    pub(super) fn with_cores(mut self, cores: &[PhysicalCore]) -> Self {
        self.cpu_to_core = cores
            .iter()
            .flat_map(|core| core.logical_cpus.iter().map(move |&cpu| (cpu, core.index)))
            .collect();
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether use can be told now: there is a source and it can be read.
    /// A computer whose use cannot be told is not an unused one.
    pub(super) fn measurable(&self) -> bool {
        self.source.is_some() && !self.state().failing
    }

    /// Whether per-physical-core use can be told right now.
    /// One failed reading does not drop it; only [`UseMeter::unreadable`] does.
    pub(super) fn per_core_measurable(&self) -> bool {
        let state = self.state();
        let unreadable = self.source.is_none()
            || state.failed_in_a_row >= USE_TABLE.unreadable_after_failed_reads;
        !unreadable && !self.cpu_to_core.is_empty() && state.has_cpu_shares == Some(true)
    }

    /// Whether it is already settled whether the source reports per-CPU shares.
    pub(super) fn per_core_known(&self) -> bool {
        let state = self.state();
        let unreadable = self.source.is_none()
            || state.failed_in_a_row >= USE_TABLE.unreadable_after_failed_reads;
        unreadable || self.cpu_to_core.is_empty() || state.has_cpu_shares.is_some()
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

    pub(super) fn core_busy_ms(&self, core: u32) -> u64 {
        self.state().core_busy_ms.get(&core).copied().unwrap_or(0)
    }

    pub(super) fn counted(&self) -> Counted {
        let state = self.state();
        Counted {
            busy_ms: state.busy_ms,
            read_ms: state.read_ms,
            core_busy_ms: state.core_busy_ms.clone(),
        }
    }

    /// Starts counting anew: a consultation was made.
    pub(super) fn forget(&self) {
        let mut state = self.state();
        state.busy_ms = 0;
        state.core_busy_ms.clear();
        state.read_ms = 0;
    }

    /// Resets whole-computer busy time for the next consultation while keeping
    /// per-core progress for a deferred trial that stays in place.
    pub(super) fn forget_whole(&self) {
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
                // Update even for the initial reading that only marks the
                // start of a stretch; Ok(None) and errors leave it intact.
                state.has_cpu_shares = Some(!reading.cpus.is_empty());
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
                let threshold = f64::from(USE_TABLE.core_busy_percent);
                let busy_cores: BTreeSet<u32> = reading
                    .cpus
                    .iter()
                    .filter(|(_, share)| *share * 100.0 + 1e-6 >= threshold)
                    .filter_map(|(cpu, _)| self.cpu_to_core.get(cpu).copied())
                    .collect();
                for core in busy_cores {
                    let entry = state.core_busy_ms.entry(core).or_insert(0);
                    *entry = entry.saturating_add(stretch);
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
    /// With `wake`, it ends as soon as that condition is met, and says so.
    async fn sleep_in_stretches(
        &self,
        clock: &dyn Clock,
        delay: Duration,
        wake: Option<&Wake>,
    ) -> bool {
        let period = Duration::from_secs(USE_TABLE.sample_seconds);
        let mut left = delay;
        loop {
            let slice = left.min(period);
            clock.sleep(slice).await;
            left -= slice;
            self.end(clock);
            if wake.is_some_and(|need| need.reached(self)) {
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

    /// [`UseMeter::sleep`], which ends early, with `true`, as soon as `wake`
    /// is reached.
    pub(super) async fn sleep_until_used(
        &self,
        clock: &dyn Clock,
        delay: Duration,
        wake: &Wake,
    ) -> bool {
        self.begin(clock);
        self.sleep_in_stretches(clock, delay, Some(wake)).await
    }

    /// Sees `run`, which watches the computer for `duration` without a load
    /// of ours, to its end, counting the use of the computer meanwhile. Gives
    /// what it came to and the busy minutes of it (and of each core in
    /// `cores` when per-core use is measurable), `None` where nothing could
    /// be read. A run with a load, or without a source of use, is only run.
    pub(super) async fn during<T>(
        &self,
        clock: &dyn Clock,
        load: bool,
        duration: Duration,
        cores: &[u32],
        run: impl Future<Output = T>,
    ) -> (T, Spent) {
        if load || !self.has_source() {
            return (run.await, Spent::default());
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
        let counted = self.counted();
        let busy_minutes = counted.busy_minutes_since(&before);
        let core_minutes = if self.per_core_measurable() {
            cores
                .iter()
                .filter_map(|&core| Some((core, counted.core_busy_minutes_since(&before, core)?)))
                .collect()
        } else {
            Vec::new()
        };
        (
            out,
            Spent {
                busy_minutes,
                core_minutes,
            },
        )
    }
}

impl Executor {
    /// Waits for `delay` or until a command comes, counting the use of the
    /// computer meanwhile.
    pub(super) async fn sleep(&mut self, delay: Duration) {
        // A limit trial that waits for the computer to be idle ends the wait.
        let gate = self.limit_wake_gate();
        let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
        self.inbox
            .unless_command(async {
                tokio::select! {
                    biased;
                    () = idle_or_never(gate) => (),
                    () = meter.sleep(clock.as_ref(), delay) => (),
                }
            })
            .await;
    }

    /// Like [`Executor::sleep`], but while a consultation waits for use it
    /// ends as soon as the use is there (or the computer becomes idle for a
    /// deferred idle test). `true` then.
    pub(super) async fn sleep_held(&mut self, delay: Duration) -> bool {
        let idle_gate = self.idle_wake_gate();
        let Some(need) = self.wake_for_use() else {
            if idle_gate.is_none() {
                self.sleep(delay).await;
                return false;
            }
            let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
            return self
                .inbox
                .unless_command(async {
                    tokio::select! {
                        biased;
                        () = idle_or_never(idle_gate) => true,
                        () = meter.sleep(clock.as_ref(), delay) => false,
                    }
                })
                .await
                .unwrap_or(false);
        };
        let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
        self.inbox
            .unless_command(async {
                tokio::select! {
                    biased;
                    () = idle_or_never(idle_gate) => true,
                    woke = meter.sleep_until_used(clock.as_ref(), delay, &need) => woke,
                }
            })
            .await
            .unwrap_or(false)
    }

    /// The busy time that ends the wait of a deferred trial or a consultation
    /// that is held for lack of use; `None` when none is.
    pub(super) fn wake_for_use(&self) -> Option<Wake> {
        let ms = u64::from(USE_TABLE.busy_minutes_needed) * 60_000;
        if self.deferred_restart_allowed() && self.deferred_waits() {
            if self.use_meter.per_core_measurable() {
                let cores = self.deferred_use_cores();
                let whole = self.deferred_use_whole();
                if !cores.is_empty() && whole {
                    Some(Wake::CoresAndWhole { cores, ms })
                } else if !cores.is_empty() {
                    Some(Wake::Cores { cores, ms })
                } else {
                    Some(Wake::Whole(ms))
                }
            } else if !self.use_meter.per_core_known() && self.deferred_has_co_cores() {
                Some(Wake::WholeOrPerCore(ms))
            } else {
                Some(Wake::Whole(ms))
            }
        } else if self.held_for_use() {
            Some(Wake::Whole(ms))
        } else {
            None
        }
    }

    /// Why the brain waits when it is for use: a trial that was put off waits
    /// to be tried again, which says more than a consultation that waits.
    pub(super) fn use_wait_reason(&self) -> Option<WaitReason> {
        if self.deferred_waits() && !self.deferred_missing.is_empty()
            || !self.trial_missing.is_empty()
            || !self.slot_missing.is_empty()
        {
            // No amount of use helps: the knob has to come back first.
            Some(WaitReason::KnobNotOffered)
        } else if self.deferred_waits() {
            Some(WaitReason::TrialNeedsUse)
        } else if self.waiting_start().is_some_and(|s| s != Start::Paused) {
            Some(WaitReason::NotIdle)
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
        self.consult_due() && !self.quiet_while_waiting() && self.use_allows_a_consultation()
    }

    /// Whether the consultation the time asks for is due but waits for the
    /// computer to be used.
    pub(super) fn held_for_use(&self) -> bool {
        self.consult_due() && !self.quiet_while_waiting() && !self.use_allows_a_consultation()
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

        fn awake_ms(&self) -> u64 {
            self.now_unix_ms()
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
        let (seen, spent) = meter
            .during(&clock, true, 5 * MINUTE, &[], async {
                clock.advance(5 * MINUTE);
                7
            })
            .await;
        assert_eq!((seen, spent.busy_minutes), (7, None));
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
        assert_eq!(meter.counted().busy_minutes_since(&before), Some(2));
        let after = meter.counted();
        // Nothing read since.
        assert_eq!(meter.counted().busy_minutes_since(&after), None);
        meter.forget();
        assert_eq!(meter.busy_ms(), 0);
    }

    fn reading_cpus(
        whole: f64,
        busiest: f64,
        cpus: &[(u32, f64)],
    ) -> Result<Option<CpuUtilisation>, PlatformError> {
        Ok(Some(CpuUtilisation {
            whole,
            busiest,
            cpus: cpus.iter().copied().collect(),
        }))
    }

    fn two_cores() -> Vec<aituner_platform::PhysicalCore> {
        vec![
            aituner_platform::PhysicalCore {
                index: 0,
                logical_cpus: vec![0, 2],
                package: 0,
                core_id: 0,
                l3_id: None,
            },
            aituner_platform::PhysicalCore {
                index: 1,
                logical_cpus: vec![1, 3],
                package: 0,
                core_id: 1,
                l3_id: None,
            },
        ]
    }

    #[tokio::test]
    async fn a_core_is_busy_when_one_of_its_logical_cpus_reaches_fifty_percent() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading_cpus(0.25, 0.5, &[(0, 0.5), (1, 0.49), (2, 0.0), (3, 0.0)]),
            ],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.core_busy_ms(0), 60_000);
        assert_eq!(meter.core_busy_ms(1), 0);
    }

    #[tokio::test]
    async fn the_second_logical_cpu_of_a_core_counts_for_that_core() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Ok(None), reading_cpus(0.25, 0.9, &[(2, 0.9)])]);
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.core_busy_ms(0), 60_000);
        assert_eq!(meter.core_busy_ms(1), 0);
    }

    #[tokio::test]
    async fn a_stretch_that_held_a_sleep_counts_for_no_core() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading_cpus(0.5, 0.9, &[(0, 0.9)]),
                reading_cpus(0.5, 0.9, &[(0, 0.9)]),
            ],
        );
        source
            .jump
            .lock()
            .unwrap()
            .extend([Duration::ZERO, Duration::from_secs(3 * 3600)]);
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, 2 * MINUTE).await;
        assert_eq!(meter.core_busy_ms(0), 60_000);
    }

    #[tokio::test]
    async fn forgetting_clears_the_cores_too() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Ok(None), reading_cpus(0.5, 0.9, &[(0, 0.9)])]);
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.core_busy_ms(0), 60_000);
        meter.forget();
        assert_eq!(meter.core_busy_ms(0), 0);
    }

    #[tokio::test]
    async fn per_core_use_between_two_counts_is_told_in_minutes() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.0)]),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.0)]),
            ],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        let before = meter.counted();
        meter.sleep(&clock, 2 * MINUTE).await;
        let after = meter.counted();
        assert_eq!(after.core_busy_minutes_since(&before, 0), Some(2));
        assert_eq!(after.core_busy_minutes_since(&before, 1), Some(0));
        assert_eq!(after.core_busy_ms_since(&before, 0), 120_000);
        assert_eq!(after.core_busy_minutes_since(&after, 0), None);
    }

    #[tokio::test]
    async fn per_core_use_cannot_be_told_from_readings_without_cpu_shares() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading(0.9, 0.9),
                reading_cpus(0.9, 0.9, &[(0, 0.9)]),
                Ok(None),
            ],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        assert!(!meter.per_core_known());
        assert!(!meter.per_core_measurable());
        meter.sleep(&clock, MINUTE).await;
        assert!(meter.per_core_known());
        assert!(!meter.per_core_measurable());
        meter.sleep(&clock, MINUTE).await;
        assert!(meter.per_core_measurable());
        // An Ok(None) reading (no tick passed) leaves the flag as it was.
        meter.sleep(&clock, MINUTE).await;
        assert!(meter.per_core_measurable());
        // No source at all.
        assert!(
            !UseMeter::new(None)
                .with_cores(&two_cores())
                .per_core_measurable()
        );
        // Empty layout even when readings carry CPU shares.
        let clock2 = ManualClock::new(1_000_000);
        let source2 = Scripted::new(&clock2, vec![Ok(None), reading_cpus(0.9, 0.9, &[(0, 0.9)])]);
        let no_layout = UseMeter::new(Some(source2));
        no_layout.sleep(&clock2, MINUTE).await;
        assert!(!no_layout.per_core_measurable());
        assert!(no_layout.per_core_known());
    }

    #[tokio::test]
    async fn during_gives_the_minutes_of_the_listed_cores() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![Ok(None), reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.0)])],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        let (_, spent) = meter
            .during(&clock, false, MINUTE, &[0, 1], async {
                clock.advance(MINUTE);
            })
            .await;
        assert_eq!(spent.busy_minutes, Some(1));
        assert_eq!(spent.core_minutes, vec![(0, 1), (1, 0)]);

        let (_, loaded) = meter
            .during(&clock, true, MINUTE, &[0, 1], async {
                clock.advance(MINUTE);
            })
            .await;
        assert_eq!(loaded.busy_minutes, None);
        assert!(loaded.core_minutes.is_empty());
    }

    #[tokio::test]
    async fn a_wake_on_cores_ends_the_sleep_when_every_core_has_its_minutes() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.9)]),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.9)]),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.0)]),
            ],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        let wake = Wake::Cores {
            cores: vec![0, 1],
            ms: 120_000,
        };
        assert!(meter.sleep_until_used(&clock, 3 * MINUTE, &wake).await);
        assert_eq!(clock.now_unix_ms(), 1_000_000 + 2 * 60_000);

        let clock2 = ManualClock::new(1_000_000);
        let source2 = Scripted::new(
            &clock2,
            vec![
                Ok(None),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.9)]),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.0)]),
                reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.0)]),
            ],
        );
        let meter2 = UseMeter::new(Some(source2)).with_cores(&two_cores());
        let unreachable = Wake::Cores {
            cores: vec![0, 1],
            ms: 180_000,
        };
        assert!(
            !meter2
                .sleep_until_used(&clock2, 3 * MINUTE, &unreachable)
                .await
        );
        assert_eq!(clock2.now_unix_ms(), 1_000_000 + 3 * 60_000);
    }

    #[tokio::test]
    async fn wake_variants_respect_combined_and_unknown_per_core_rules() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading_cpus(0.1, 0.5, &[(0, 0.9)]),
                reading_cpus(0.5, 0.9, &[(0, 0.9)]),
            ],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        let wake = Wake::CoresAndWhole {
            cores: vec![0],
            ms: 60_000,
        };
        assert!(meter.sleep_until_used(&clock, 3 * MINUTE, &wake).await);
        assert_eq!(clock.now_unix_ms(), 1_000_000 + 2 * 60_000);

        // WholeOrPerCore wakes on first reading with CPU shares, not on whole-only.
        let clock2 = ManualClock::new(1_000_000);
        let source2 = Scripted::new(
            &clock2,
            vec![Ok(None), reading(0.1, 0.1), reading(0.1, 0.1)],
        );
        let meter2 = UseMeter::new(Some(source2)).with_cores(&two_cores());
        assert!(
            !meter2
                .sleep_until_used(&clock2, 2 * MINUTE, &Wake::WholeOrPerCore(60_000))
                .await
        );
        let clock3 = ManualClock::new(1_000_000);
        let source3 = Scripted::new(&clock3, vec![Ok(None), reading_cpus(0.1, 0.1, &[(0, 0.1)])]);
        let meter3 = UseMeter::new(Some(source3)).with_cores(&two_cores());
        assert!(
            meter3
                .sleep_until_used(&clock3, 2 * MINUTE, &Wake::WholeOrPerCore(60_000))
                .await
        );
        assert_eq!(clock3.now_unix_ms(), 1_000_000 + 60_000);
    }

    #[tokio::test]
    async fn a_single_failed_read_does_not_drop_per_core_measurability() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![
                Ok(None),
                reading_cpus(0.5, 0.9, &[(0, 0.9)]),
                Err(PlatformError::Io("transient".into())),
                Err(PlatformError::Io("transient".into())),
                Err(PlatformError::Io("gone".into())),
            ],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, MINUTE).await;
        assert!(meter.per_core_measurable());
        assert!(meter.per_core_known());

        // One and two failed reads do not prove the source is gone.
        meter.end(&clock);
        assert!(meter.per_core_measurable());
        assert!(!meter.unreadable());
        meter.end(&clock);
        assert!(meter.per_core_measurable());
        assert!(!meter.unreadable());

        // Three failed reads in a row make it unreadable.
        meter.end(&clock);
        assert!(meter.unreadable());
        assert!(!meter.per_core_measurable());
    }

    #[tokio::test]
    async fn smt_siblings_on_same_core_count_once_per_stretch() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![Ok(None), reading_cpus(0.5, 0.9, &[(0, 0.9), (2, 0.9)])],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.core_busy_ms(0), 60_000);
        assert_eq!(meter.core_busy_ms(1), 0);
    }

    #[tokio::test]
    async fn unknown_logical_cpu_is_ignored() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Ok(None), reading_cpus(0.5, 0.9, &[(99, 0.9)])]);
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.core_busy_ms(0), 0);
        assert_eq!(meter.core_busy_ms(1), 0);
        assert_eq!(meter.core_busy_ms(99), 0);
    }

    #[test]
    fn empty_wake_cores_never_reach() {
        let meter = UseMeter::new(None);
        assert!(
            !Wake::Cores {
                cores: Vec::new(),
                ms: 0,
            }
            .reached(&meter)
        );
        assert!(
            !Wake::CoresAndWhole {
                cores: Vec::new(),
                ms: 0,
            }
            .reached(&meter)
        );
    }

    #[tokio::test]
    async fn during_on_whole_only_source_leaves_core_minutes_empty() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(&clock, vec![Ok(None), reading(0.9, 0.9)]);
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        let (_, spent) = meter
            .during(&clock, false, MINUTE, &[0, 1], async {
                clock.advance(MINUTE);
            })
            .await;
        assert_eq!(spent.busy_minutes, Some(1));
        assert!(spent.core_minutes.is_empty());
    }

    #[tokio::test]
    async fn forget_whole_resets_whole_busy_time_but_keeps_core_busy_time() {
        let clock = ManualClock::new(1_000_000);
        let source = Scripted::new(
            &clock,
            vec![Ok(None), reading_cpus(0.5, 0.9, &[(0, 0.9), (1, 0.0)])],
        );
        let meter = UseMeter::new(Some(source)).with_cores(&two_cores());
        meter.sleep(&clock, MINUTE).await;
        assert_eq!(meter.busy_ms(), 60_000);
        assert_eq!(meter.core_busy_ms(0), 60_000);

        meter.forget_whole();
        assert_eq!(meter.busy_ms(), 0);
        assert_eq!(meter.core_busy_ms(0), 60_000);
    }
}
