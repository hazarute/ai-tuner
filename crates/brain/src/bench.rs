//! The test bench: runs one load pattern while sampling the hardware daemon.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use aituner_ai::{BoxFuture, KernelErrorBrief, TrialOutcome, WindowSummary};
use aituner_platform::{KernelError, KernelLog, PlatformError};
use aituner_schema::{MetricId, PatternKind};
use aituner_stress::{ChildLoad, Pattern, StressError, StressReport};
use tokio::time::MissedTickBehavior;

use crate::clock::{Clock, SystemClock};
use crate::hwd_client::{HwdClient, HwdError};
use crate::summary::summarize;

/// How often a running test looks at its cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// Longest a look at the kernel log may take. A candidate may be on the
/// hardware meanwhile, and the heartbeat of the brain keeps the daemon from
/// taking it back, so a log that never answers must not hold the brain.
pub const KERNEL_LOG_TIMEOUT: Duration = Duration::from_secs(30);

/// One run of a load pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchRun {
    pub phase_id: String,
    pub kind: PatternKind,
    /// Logical CPU of a single-core pattern.
    pub cpu: Option<u32>,
    /// Period of the transitions pattern.
    pub period_ms: Option<u64>,
    pub duration: Duration,
    /// Time between telemetry samples.
    pub sampling: Duration,
    /// Metrics to summarize; empty means all of them.
    pub metrics: Vec<MetricId>,
    /// `false` only observes the computer in normal use.
    pub load: bool,
}

/// Why a run was cut short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    UserReturned,
    Crashed,
    Stopped,
    /// The daemon took the candidate back.
    HwdReverted,
}

#[derive(Debug, Default)]
struct CancelState {
    flag: Arc<AtomicBool>,
    reason: OnceLock<Interrupt>,
}

/// Asks a run to stop. Clones share the same state; the first reason wins.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<CancelState>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self, why: Interrupt) {
        // The reason first, so that whoever sees the flag finds it.
        let _ = self.0.reason.set(why);
        self.0.flag.store(true, Ordering::SeqCst);
    }

    pub fn reason(&self) -> Option<Interrupt> {
        self.0.reason.get().copied()
    }

    /// Set once the token is cancelled.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.0.flag.clone()
    }
}

/// What a run showed.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    /// The summary that may be sent to the model.
    pub window: WindowSummary,
    /// Hardware errors logged during the run, with their log lines. These
    /// stay on the machine.
    pub kernel_errors: Vec<KernelError>,
    /// Computations of the load that gave a wrong result.
    pub mismatches: u64,
    /// The logical CPUs those computations ran on, each once, lowest first.
    /// Only the first few findings of a CPU are kept by the load, so this
    /// names CPUs, not computations. Stays on the machine like the log lines.
    pub mismatch_cpus: Vec<u32>,
    /// The load itself crashed, while the computer went on.
    pub load_crash: Option<LoadCrash>,
    pub interrupted: Option<Interrupt>,
}

/// A load that crashed: it panicked, or its process died of a signal that an
/// unstable CPU makes a program die of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadCrash {
    /// The logical CPU it crashed on, where one is known.
    pub cpu: Option<u32>,
}

/// How the load itself showed that something is wrong with the values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoadFault {
    pub(crate) outcome: TrialOutcome,
    /// The logical CPUs it showed on, as far as they are known.
    pub(crate) cpus: Vec<u32>,
}

impl Observation {
    /// What the load itself showed, if anything. One that crashed says more
    /// than the wrong results before it.
    pub(crate) fn load_fault(&self) -> Option<LoadFault> {
        let outcome = match (self.load_crash, self.mismatches) {
            (Some(_), _) => TrialOutcome::LoadCrashed,
            (None, 0) => return None,
            (None, _) => TrialOutcome::ComputeMismatch,
        };
        let crashed_on = self.load_crash.and_then(|crash| crash.cpu);
        let cpus: BTreeSet<u32> = self
            .mismatch_cpus
            .iter()
            .copied()
            .chain(crashed_on)
            .collect();
        Some(LoadFault {
            outcome,
            cpus: cpus.into_iter().collect(),
        })
    }

    /// Whether the load or the log shows an error, whatever cut the run short.
    pub(crate) fn shows_error(&self) -> bool {
        self.load_fault().is_some() || !self.kernel_errors.is_empty()
    }
}

/// Why a run could not be carried out or observed.
#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    #[error("pattern {0:?} needs a cpu")]
    NeedsCpu(PatternKind),
    #[error("the transitions pattern needs a period")]
    NeedsPeriod,
    #[error("the sampling interval must not be zero")]
    ZeroSampling,
    #[error("load generator: {0}")]
    Stress(#[from] StressError),
    /// The run was told to stop, but nobody said why.
    #[error("the run was cut short without a reason")]
    CutShort,
    /// No telemetry sample could be read during the whole run.
    #[error("no telemetry: {0}")]
    Telemetry(HwdError),
    #[error("kernel log: {0}")]
    KernelLog(#[from] PlatformError),
    #[error("background task failed: {0}")]
    Task(String),
}

/// Something that can run load patterns and report hardware errors.
pub trait TestBench: Send {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>>;

    /// Hardware errors of this boot logged at or after `since_unix_ms`.
    fn errors_since<'a>(
        &'a mut self,
        since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>>;

    /// Names the current boot, whose errors are the only ones
    /// [`TestBench::errors_since`] finds. `None` means it cannot be told.
    fn boot_id(&self) -> Option<String> {
        None
    }
}

/// The signature of [`ChildLoad::run`] and of [`aituner_stress::run`].
type LoadFn =
    dyn Fn(&Pattern, Duration, &AtomicBool) -> Result<StressReport, StressError> + Send + Sync;

/// The test bench of this computer. It works in real time.
pub struct LocalBench {
    hwd: Arc<dyn HwdClient>,
    kernel_log: Arc<dyn KernelLog>,
    load: Arc<LoadFn>,
    /// How long a look at the kernel log may take.
    pub kernel_log_timeout: Duration,
}

impl LocalBench {
    /// A bench whose loads run in `child`.
    pub fn new(hwd: Arc<dyn HwdClient>, kernel_log: Arc<dyn KernelLog>, child: ChildLoad) -> Self {
        Self {
            hwd,
            kernel_log,
            load: Arc::new(move |pattern, duration, stop| child.run(pattern, duration, stop)),
            kernel_log_timeout: KERNEL_LOG_TIMEOUT,
        }
    }
}

impl TestBench for LocalBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(self.observe(run, cancel))
    }

    fn errors_since<'a>(
        &'a mut self,
        since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(self.read_kernel_log(since_unix_ms))
    }

    fn boot_id(&self) -> Option<String> {
        self.kernel_log.boot_id()
    }
}

/// What the load did, and why it stopped early if pinning failed or it
/// crashed.
struct LoadOutcome {
    report: StressReport,
    pin_failure: Option<String>,
    crash: Option<LoadCrash>,
}

impl From<StressReport> for LoadOutcome {
    fn from(report: StressReport) -> Self {
        Self {
            report,
            pin_failure: None,
            crash: None,
        }
    }
}

/// What the telemetry reader collected during one run.
#[derive(Default)]
struct Telemetry {
    samples: Vec<(MetricId, f64)>,
    answered: bool,
    failure: Option<HwdError>,
}

/// Tells the load thread to stop when the run is over or abandoned. A
/// blocking thread does not end just because nobody waits for it.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl LocalBench {
    /// Runs the load, or waits, while reading telemetry.
    ///
    /// A run that could not be observed is an error rather than a clean
    /// window, unless it already shows a failure or was cut short: that
    /// must not be lost.
    async fn observe(
        &self,
        run: &BenchRun,
        cancel: CancelToken,
    ) -> Result<Observation, BenchError> {
        let pattern = pattern_of(run)?;
        if run.sampling.is_zero() {
            return Err(BenchError::ZeroSampling);
        }
        let started_unix_ms = SystemClock.now_unix_ms();
        let mut telemetry = Telemetry::default();
        let work = async {
            if run.load {
                self.run_load(pattern, run.duration, &cancel).await
            } else {
                let ran = wait(run.duration, &cancel).await;
                let ran_ms = u64::try_from(ran.as_millis()).unwrap_or(u64::MAX);
                Ok(nothing_done(pattern, ran_ms).into())
            }
        };
        // Dropping the reader also abandons a request that hangs.
        let LoadOutcome {
            report,
            pin_failure,
            crash,
        } = tokio::select! {
            done = work => done?,
            never = self.read_telemetry(run, &mut telemetry) => match never {},
        };
        // The flag first: a token sets its reason before the flag.
        let cut = cancel.flag().load(Ordering::SeqCst);
        let interrupted = cancel.reason();
        let mismatches = report.mismatch_count;
        let mismatch_cpus: Vec<u32> = report
            .mismatches
            .iter()
            .map(|found| found.cpu)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let beyond_doubt = mismatches > 0 || crash.is_some() || interrupted.is_some();

        let kernel_errors = match self.read_kernel_log(started_unix_ms).await {
            Ok(errors) => errors,
            Err(_) if beyond_doubt => Vec::new(),
            Err(e) => return Err(e),
        };
        // A load that could not be placed on its CPUs tested too little to
        // count as passed.
        if let Some(message) = pin_failure
            && !beyond_doubt
            && kernel_errors.is_empty()
        {
            return Err(BenchError::Stress(StressError::Affinity {
                message,
                partial: Box::new(report),
            }));
        }
        if cut && !beyond_doubt && kernel_errors.is_empty() {
            return Err(BenchError::CutShort);
        }
        if !telemetry.answered && !beyond_doubt && kernel_errors.is_empty() {
            let failure = telemetry
                .failure
                .unwrap_or_else(|| HwdError::Unavailable("no answer during the whole run".into()));
            return Err(BenchError::Telemetry(failure));
        }

        let ran_ms = report.ran_ms;
        let iterations_per_s = if ran_ms == 0 {
            0.0
        } else {
            report.iterations as f64 / (ran_ms as f64 / 1000.0)
        };
        let window = WindowSummary {
            phase_id: run.phase_id.clone(),
            pattern: run.kind,
            cpu: run.cpu,
            // Time actually run, to the nearest minute.
            minutes: u32::try_from(ran_ms.saturating_add(30_000) / 60_000).unwrap_or(u32::MAX),
            load: run.load,
            busy_minutes: None,
            core_busy_minutes: Vec::new(),
            metrics: summarize(&telemetry.samples),
            iterations_per_s,
            mismatches,
            load_crashed: crash.is_some(),
            kernel_errors: kernel_errors
                .iter()
                .map(|e| KernelErrorBrief {
                    kind: e.kind.clone(),
                    cpu: e.cpu,
                })
                .collect(),
        };
        Ok(Observation {
            window,
            kernel_errors,
            mismatches,
            mismatch_cpus,
            load_crash: crash,
            interrupted,
        })
    }

    /// Runs the load until it ends or `cancel` is set. The thread that waits
    /// for it is one of its own.
    async fn run_load(
        &self,
        pattern: Pattern,
        duration: Duration,
        cancel: &CancelToken,
    ) -> Result<LoadOutcome, BenchError> {
        let cancelled = cancel.flag();
        // A flag of its own: abandoning a run must not cancel the token,
        // which may serve further runs.
        let stop = StopOnDrop(Arc::new(AtomicBool::new(cancelled.load(Ordering::SeqCst))));
        let load = self.load.clone();
        let flag = stop.0.clone();
        let asked = pattern.clone();
        let mut task = tokio::task::spawn_blocking(move || load(&asked, duration, &flag));
        let joined = loop {
            if cancelled.load(Ordering::SeqCst) {
                stop.0.store(true, Ordering::SeqCst);
            }
            if let Ok(joined) = tokio::time::timeout(CANCEL_POLL, &mut task).await {
                break joined;
            }
        };
        match joined.map_err(|e| BenchError::Task(e.to_string()))? {
            Ok(report) => Ok(report.into()),
            // What ran before the pinning failed still counts.
            Err(StressError::Affinity { message, partial }) => Ok(LoadOutcome {
                pin_failure: Some(message),
                ..LoadOutcome::from(*partial)
            }),
            // And what ran before a crash. How it crashed stays here.
            Err(StressError::Crashed { cpu, how, partial }) => {
                eprintln!("brain: the test load crashed: {how}");
                Ok(LoadOutcome {
                    crash: Some(LoadCrash { cpu }),
                    ..LoadOutcome::from(*partial)
                })
            }
            // Told to stop, it did not in time, and has no report to give.
            Err(StressError::Child(why)) if cancel.reason().is_some() => {
                eprintln!("brain: the cancelled test load: {why}");
                Ok(nothing_done(pattern, 0).into())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Samples the daemon until dropped. A missed sample is not fatal.
    async fn read_telemetry(&self, run: &BenchRun, out: &mut Telemetry) -> Infallible {
        let mut ticks = tokio::time::interval(run.sampling);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            match self.hwd.telemetry().await {
                Ok(samples) => {
                    out.answered = true;
                    out.samples.extend(
                        samples
                            .into_iter()
                            .filter(|s| run.metrics.is_empty() || run.metrics.contains(&s.metric))
                            .map(|s| (s.metric, s.value)),
                    );
                }
                Err(e) => out.failure = Some(e),
            }
        }
    }

    async fn read_kernel_log(&self, since_unix_ms: u64) -> Result<Vec<KernelError>, BenchError> {
        let log = self.kernel_log.clone();
        let look = tokio::task::spawn_blocking(move || log.errors_since(since_unix_ms));
        // The blocking call itself cannot be stopped; it is only left behind.
        tokio::time::timeout(self.kernel_log_timeout, look)
            .await
            .map_err(|_| {
                BenchError::KernelLog(PlatformError::Io(format!(
                    "the kernel log did not answer within {} s",
                    self.kernel_log_timeout.as_secs_f32()
                )))
            })?
            .map_err(|e| BenchError::Task(e.to_string()))?
            .map_err(BenchError::from)
    }
}

/// The load pattern a run asks for.
fn pattern_of(run: &BenchRun) -> Result<Pattern, BenchError> {
    let cpu = || run.cpu.ok_or(BenchError::NeedsCpu(run.kind));
    Ok(match run.kind {
        PatternKind::CpuSingleCoreLight => Pattern::SingleCoreLight { cpu: cpu()? },
        PatternKind::CpuSingleCoreHeavy => Pattern::SingleCoreHeavy { cpu: cpu()? },
        PatternKind::CpuAllCoreHeavy => Pattern::AllCoreHeavy { cpus: Vec::new() },
        PatternKind::CpuTransitions => Pattern::Transitions {
            cpu: cpu()?,
            period_ms: run.period_ms.ok_or(BenchError::NeedsPeriod)?,
        },
        PatternKind::Idle => Pattern::Idle,
    })
}

/// The report of a run that made no computation.
fn nothing_done(pattern: Pattern, ran_ms: u64) -> StressReport {
    StressReport {
        pattern,
        ran_ms,
        iterations: 0,
        mismatch_count: 0,
        mismatches: Vec::new(),
    }
}

/// Waits for `duration` or until `cancel` is set, and says how long it was.
async fn wait(duration: Duration, cancel: &CancelToken) -> Duration {
    let cancelled = cancel.flag();
    let started = Instant::now();
    loop {
        let left = duration.saturating_sub(started.elapsed());
        if left.is_zero() || cancelled.load(Ordering::SeqCst) {
            return started.elapsed();
        }
        tokio::time::sleep(left.min(CANCEL_POLL)).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use aituner_platform::{BootScan, KernelErrorKind, NoKernelLog};
    use aituner_schema::{Event, Goal, KnobChange, KnobState, Sample, Status};
    use aituner_stress::Mismatch;

    use super::*;
    use crate::hwd_client::HelloInfo;

    /// A daemon that only has telemetry.
    enum StubHwd {
        Answers(Vec<Sample>),
        /// Refuses every request.
        Gone,
        /// Never answers.
        Silent,
    }

    fn unused<'a, T: 'a>() -> BoxFuture<'a, T> {
        Box::pin(async { panic!("the bench only reads telemetry") })
    }

    impl HwdClient for StubHwd {
        fn telemetry(&self) -> BoxFuture<'_, Result<Vec<Sample>, HwdError>> {
            Box::pin(async move {
                match self {
                    Self::Answers(samples) => Ok(samples.clone()),
                    Self::Gone => Err(HwdError::Unavailable("gone".into())),
                    Self::Silent => std::future::pending().await,
                }
            })
        }
        fn hello(&self) -> BoxFuture<'_, Result<HelloInfo, HwdError>> {
            unused()
        }
        fn status(&self) -> BoxFuture<'_, Result<Status, HwdError>> {
            unused()
        }
        fn knobs(&self) -> BoxFuture<'_, Result<Vec<KnobState>, HwdError>> {
            unused()
        }
        fn set_goal(&self, _goal: Goal) -> BoxFuture<'_, Result<(), HwdError>> {
            unused()
        }
        fn apply_candidate(&self, _c: Vec<KnobChange>) -> BoxFuture<'_, Result<(), HwdError>> {
            unused()
        }
        fn promote(&self) -> BoxFuture<'_, Result<(), HwdError>> {
            unused()
        }
        fn revert(&self) -> BoxFuture<'_, Result<(), HwdError>> {
            unused()
        }
        fn mark_failed(&self, _note: String) -> BoxFuture<'_, Result<(), HwdError>> {
            unused()
        }
        fn heartbeat(&self) -> BoxFuture<'_, Result<(), HwdError>> {
            unused()
        }
        fn events_since(&self, _seq: u64) -> BoxFuture<'_, Result<Vec<Event>, HwdError>> {
            unused()
        }
    }

    /// Answers every query with the same result and records the start asked for.
    struct StubLog {
        answer: Result<Vec<KernelError>, PlatformError>,
        since: Mutex<Vec<u64>>,
    }

    impl KernelLog for StubLog {
        fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
            Ok(None)
        }
        fn errors_since(&self, since: u64) -> Result<Vec<KernelError>, PlatformError> {
            self.since.lock().unwrap().push(since);
            self.answer.clone()
        }
        fn boot_id(&self) -> Option<String> {
            Some("boot-of-the-log".into())
        }
    }

    fn log(answer: Result<Vec<KernelError>, PlatformError>) -> Arc<StubLog> {
        Arc::new(StubLog {
            answer,
            since: Mutex::new(Vec::new()),
        })
    }

    fn sample(metric: &str, value: f64) -> Sample {
        Sample {
            metric: metric.parse().unwrap(),
            value,
        }
    }

    fn hwd() -> Arc<StubHwd> {
        Arc::new(StubHwd::Answers(vec![
            sample("cpu.temp_c", 50.0),
            sample("cpu.package_w", f64::NAN),
            sample("gpu.temp_c", 40.0),
        ]))
    }

    fn a_run(load: bool) -> BenchRun {
        BenchRun {
            phase_id: "p1".into(),
            kind: PatternKind::CpuSingleCoreHeavy,
            cpu: Some(3),
            period_ms: None,
            duration: Duration::from_millis(200),
            sampling: Duration::from_millis(20),
            metrics: Vec::new(),
            load,
        }
    }

    fn report(pattern: &Pattern, ran_ms: u64, iterations: u64, bad: u64) -> StressReport {
        StressReport {
            pattern: pattern.clone(),
            ran_ms,
            iterations,
            mismatch_count: bad,
            mismatches: Vec::<Mismatch>::new(),
        }
    }

    /// For a bench that starts none.
    fn no_child() -> ChildLoad {
        ChildLoad {
            program: "/nonexistent/aituner".into(),
            args: Vec::new(),
        }
    }

    #[test]
    fn boot_is_the_one_of_the_kernel_log() {
        let bench = LocalBench::new(hwd(), log(Ok(Vec::new())), no_child());
        assert_eq!(bench.boot_id().as_deref(), Some("boot-of-the-log"));
    }

    /// A bench whose load generator is `load`.
    fn bench(
        hwd: Arc<StubHwd>,
        kernel_log: Arc<dyn KernelLog>,
        load: impl Fn(&Pattern, Duration, &AtomicBool) -> Result<StressReport, StressError>
        + Send
        + Sync
        + 'static,
    ) -> LocalBench {
        LocalBench {
            load: Arc::new(load),
            ..LocalBench::new(hwd, kernel_log, no_child())
        }
    }

    #[tokio::test]
    async fn normal_use_runs_no_load() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let mut b = bench(hwd(), Arc::new(NoKernelLog), move |p, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(report(p, 1, 1, 0))
        });
        let started = Instant::now();

        let seen = b.run(&a_run(false), CancelToken::new()).await.unwrap();

        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!seen.window.load);
        assert_eq!(seen.window.iterations_per_s, 0.0);
        assert!(!seen.window.metrics.is_empty());
        assert_eq!(seen.interrupted, None);
    }

    #[tokio::test]
    async fn observation_without_load_can_be_cancelled() {
        let mut b = LocalBench::new(hwd(), Arc::new(NoKernelLog), no_child());
        let run = BenchRun {
            duration: Duration::from_secs(60),
            sampling: Duration::from_secs(60),
            ..a_run(false)
        };
        let token = CancelToken::new();
        let remote = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            remote.cancel(Interrupt::Stopped);
        });
        let started = Instant::now();

        let seen = b.run(&run, token).await.unwrap();

        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(seen.interrupted, Some(Interrupt::Stopped));
    }

    #[test]
    fn first_cancel_reason_wins() {
        let token = CancelToken::new();
        assert_eq!(token.reason(), None);
        assert!(!token.flag().load(Ordering::SeqCst));
        token.clone().cancel(Interrupt::Crashed);
        token.cancel(Interrupt::UserReturned);
        assert_eq!(token.reason(), Some(Interrupt::Crashed));
        assert!(token.flag().load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn load_gets_the_mapped_pattern() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let mut b = bench(hwd(), Arc::new(NoKernelLog), move |p, d, _| {
            seen.lock().unwrap().push((p.clone(), d));
            // Long enough for a telemetry sample to be read.
            std::thread::sleep(Duration::from_millis(30));
            Ok(report(p, 1, 1, 0))
        });
        for (kind, period_ms) in [
            (PatternKind::CpuSingleCoreLight, None),
            (PatternKind::CpuSingleCoreHeavy, None),
            (PatternKind::CpuAllCoreHeavy, None),
            (PatternKind::CpuTransitions, Some(250)),
            (PatternKind::Idle, None),
        ] {
            let run = BenchRun {
                kind,
                period_ms,
                ..a_run(true)
            };
            b.run(&run, CancelToken::new()).await.unwrap();
        }
        let patterns: Vec<_> = asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert_eq!(
            patterns,
            [
                Pattern::SingleCoreLight { cpu: 3 },
                Pattern::SingleCoreHeavy { cpu: 3 },
                Pattern::AllCoreHeavy { cpus: vec![] },
                Pattern::Transitions {
                    cpu: 3,
                    period_ms: 250
                },
                Pattern::Idle,
            ]
        );
        assert_eq!(asked.lock().unwrap()[0].1, Duration::from_millis(200));
    }

    #[tokio::test]
    async fn window_summarizes_the_run_without_log_lines() {
        let error = KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: 5,
            line: "secret-host mce line".into(),
            cpu: Some(3),
        };
        let kernel_log = log(Ok(vec![error.clone()]));
        let mut b = bench(hwd(), kernel_log.clone(), |p, _, _| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(report(p, 90_000, 180, 2))
        });
        let run = BenchRun {
            metrics: vec![
                "cpu.temp_c".parse().unwrap(),
                "cpu.package_w".parse().unwrap(),
            ],
            ..a_run(true)
        };
        let before = SystemClock.now_unix_ms();

        let seen = b.run(&run, CancelToken::new()).await.unwrap();

        let w = &seen.window;
        assert_eq!(
            (w.phase_id.as_str(), w.pattern, w.cpu, w.load),
            ("p1", PatternKind::CpuSingleCoreHeavy, Some(3), true)
        );
        assert_eq!((w.minutes, w.iterations_per_s), (2, 2.0));
        assert_eq!((w.mismatches, seen.mismatches), (2, 2));
        // Only the asked metrics, and none without a finite sample.
        let names: Vec<_> = w.metrics.iter().map(|m| m.metric.as_str()).collect();
        assert_eq!(names, ["cpu.temp_c"]);
        assert_eq!(seen.kernel_errors, [error]);
        assert_eq!(
            w.kernel_errors,
            [KernelErrorBrief {
                kind: KernelErrorKind::Mce,
                cpu: Some(3)
            }]
        );
        assert!(!serde_json::to_string(w).unwrap().contains("secret-host"));
        let since = kernel_log.since.lock().unwrap().clone();
        assert!(since[0] >= before && since[0] <= SystemClock.now_unix_ms());
    }

    #[tokio::test]
    async fn pin_failure_keeps_the_partial_report() {
        // A run time of zero must not turn the rate into NaN or infinity.
        let mut b = bench(hwd(), Arc::new(NoKernelLog), |p, _, _| {
            Err(StressError::Affinity {
                message: "cpu 3".into(),
                partial: Box::new(report(p, 0, 5, 4)),
            })
        });

        let seen = b.run(&a_run(true), CancelToken::new()).await.unwrap();

        assert_eq!(seen.mismatches, 4);
        assert_eq!(seen.window.iterations_per_s, 0.0);
        assert_eq!(seen.window.minutes, 0);
    }

    #[tokio::test]
    async fn the_cpus_of_wrong_results_are_passed_on_and_stay_on_the_machine() {
        let found = |cpu| Mismatch {
            cpu,
            workload: "heavy".into(),
            detail: "secret-detail".into(),
        };
        let mut b = bench(hwd(), Arc::new(NoKernelLog), move |p, _, _| {
            // Several findings on one CPU, and the CPUs in no order.
            Ok(StressReport {
                mismatches: vec![found(11), found(3), found(3)],
                ..report(p, 200, 4, 7)
            })
        });

        let seen = b.run(&a_run(true), CancelToken::new()).await.unwrap();

        assert_eq!(seen.mismatches, 7);
        assert_eq!(seen.mismatch_cpus, [3, 11]);
        let window = serde_json::to_string(&seen.window).unwrap();
        assert!(!window.contains("mismatch_cpus") && !window.contains("secret-detail"));

        // A count without findings names no CPU.
        let mut counted = bench(hwd(), Arc::new(NoKernelLog), |p, _, _| {
            Ok(report(p, 200, 4, 2))
        });
        let seen = counted.run(&a_run(true), CancelToken::new()).await.unwrap();
        assert_eq!(seen.mismatches, 2);
        assert!(seen.mismatch_cpus.is_empty());
    }

    #[tokio::test]
    async fn pin_failure_without_findings_is_not_clean() {
        let mut b = bench(hwd(), Arc::new(NoKernelLog), |p, _, _| {
            Err(StressError::Affinity {
                message: "cpu 3".into(),
                partial: Box::new(report(p, 40, 5, 0)),
            })
        });

        let result = b.run(&a_run(true), CancelToken::new()).await;

        assert!(
            matches!(
                result,
                Err(BenchError::Stress(StressError::Affinity { .. }))
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn other_load_errors_are_errors() {
        let mut b = bench(hwd(), Arc::new(NoKernelLog), |_, _, _| {
            Err(StressError::InvalidCpu(3))
        });
        let result = b.run(&a_run(true), CancelToken::new()).await;
        assert!(
            matches!(result, Err(BenchError::Stress(StressError::InvalidCpu(3)))),
            "{result:?}"
        );
    }

    /// A load that crashed on `cpu`, with what was found until then.
    fn crashed(p: &Pattern, cpu: Option<u32>, bad: u64) -> Result<StressReport, StressError> {
        Err(StressError::Crashed {
            cpu,
            how: "SIGSEGV of secret-host".into(),
            partial: Box::new(report(p, 2000, 10, bad)),
        })
    }

    #[tokio::test]
    async fn a_crash_of_the_load_is_what_the_run_showed() {
        for (cpu, bad) in [(Some(3), 0), (None, 0), (Some(3), 2)] {
            let mut b = bench(hwd(), Arc::new(NoKernelLog), move |p, _, _| {
                std::thread::sleep(Duration::from_millis(100));
                crashed(p, cpu, bad)
            });
            let seen = b.run(&a_run(true), CancelToken::new()).await.unwrap();
            assert_eq!(seen.load_crash, Some(LoadCrash { cpu }));
            // What ran before it is kept.
            assert_eq!((seen.mismatches, seen.window.mismatches), (bad, bad));
            assert_eq!(seen.window.iterations_per_s, 5.0);
            assert_eq!(seen.interrupted, None);
            assert!(seen.window.load_crashed);
            let told = serde_json::to_string(&seen.window).unwrap();
            assert!(!told.contains("secret-host"), "{told}");
        }
    }

    #[tokio::test]
    async fn a_crash_of_the_load_is_never_thrown_away() {
        let load = |p: &Pattern, _: Duration, _: &AtomicBool| crashed(p, None, 0);
        let gone = Arc::new(StubHwd::Gone);
        let unreadable = log(Err(PlatformError::Io("denied".into())));
        let returned = CancelToken::new();
        returned.cancel(Interrupt::UserReturned);
        let cut = CancelToken::new();
        cut.flag().store(true, Ordering::SeqCst);
        for (hwd, kernel_log, token) in [
            (gone, log(Ok(Vec::new())), CancelToken::new()),
            (hwd(), unreadable, CancelToken::new()),
            (hwd(), log(Ok(Vec::new())), returned),
            (hwd(), log(Ok(Vec::new())), cut),
        ] {
            let why = token.reason();
            let mut b = bench(hwd, kernel_log, load);
            let seen = b.run(&a_run(true), token).await.unwrap();
            assert_eq!(seen.load_crash, Some(LoadCrash { cpu: None }));
            assert_eq!(seen.interrupted, why);
        }
    }

    #[tokio::test]
    async fn a_machine_check_beside_a_crash_keeps_its_core() {
        let error = KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: 5,
            line: "mce".into(),
            cpu: Some(7),
        };
        let load = |p: &Pattern, _: Duration, _: &AtomicBool| crashed(p, None, 0);
        let mut b = bench(hwd(), log(Ok(vec![error.clone()])), load);
        let seen = b.run(&a_run(true), CancelToken::new()).await.unwrap();
        assert_eq!(seen.load_crash, Some(LoadCrash { cpu: None }));
        assert_eq!(seen.kernel_errors, [error]);
    }

    /// A child that had to be killed because it did not stop has nothing to
    /// tell, but the run was cut short like any other. The log still counts.
    #[tokio::test]
    async fn a_child_without_a_report_says_nothing_of_a_cancelled_run() {
        let gone =
            |_: &Pattern, _: Duration, _: &AtomicBool| Err(StressError::Child("killed".into()));
        let mce = KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: 5,
            line: "mce".into(),
            cpu: None,
        };
        for errors in [Vec::new(), vec![mce]] {
            let token = CancelToken::new();
            token.cancel(Interrupt::UserReturned);
            let mut b = bench(hwd(), log(Ok(errors.clone())), gone);
            let seen = b.run(&a_run(true), token).await.unwrap();
            assert_eq!(seen.interrupted, Some(Interrupt::UserReturned));
            assert_eq!(seen.load_crash, None);
            assert_eq!(seen.kernel_errors, errors);
        }

        let mut b = bench(hwd(), Arc::new(NoKernelLog), gone);
        let result = b.run(&a_run(true), CancelToken::new()).await;
        assert!(
            matches!(result, Err(BenchError::Stress(StressError::Child(_)))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn unusable_runs_are_refused() {
        let mut b = LocalBench::new(hwd(), Arc::new(NoKernelLog), no_child());
        let run = BenchRun {
            kind: PatternKind::CpuTransitions,
            ..a_run(true)
        };
        let result = b.run(&run, CancelToken::new()).await;
        assert!(matches!(result, Err(BenchError::NeedsPeriod)), "{result:?}");
        let run = BenchRun {
            sampling: Duration::ZERO,
            ..a_run(true)
        };
        let result = b.run(&run, CancelToken::new()).await;
        assert!(
            matches!(result, Err(BenchError::ZeroSampling)),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn run_without_any_telemetry_is_not_clean() {
        let dead = Arc::new(StubHwd::Gone);
        let clean = |p: &Pattern, _: Duration, _: &AtomicBool| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(report(p, 100, 1, 0))
        };
        let mut b = bench(dead.clone(), Arc::new(NoKernelLog), clean);
        let result = b.run(&a_run(true), CancelToken::new()).await;
        assert!(
            matches!(result, Err(BenchError::Telemetry(_))),
            "{result:?}"
        );

        // Evidence of an unstable setting is never thrown away.
        let mut b = bench(dead, Arc::new(NoKernelLog), |p, _, _| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(report(p, 100, 1, 1))
        });
        let seen = b.run(&a_run(true), CancelToken::new()).await.unwrap();
        assert_eq!(seen.mismatches, 1);
    }

    #[tokio::test]
    async fn run_with_no_telemetry_answer_at_all_is_not_clean() {
        let silent = Arc::new(StubHwd::Silent);
        let mut b = bench(silent.clone(), Arc::new(NoKernelLog), |p, _, _| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(report(p, 100, 1, 0))
        });
        let result = b.run(&a_run(true), CancelToken::new()).await;
        assert!(
            matches!(result, Err(BenchError::Telemetry(_))),
            "{result:?}"
        );

        // A run cut short or showing a failure is still reported.
        let token = CancelToken::new();
        token.cancel(Interrupt::UserReturned);
        let seen = b.run(&a_run(false), token).await.unwrap();
        assert_eq!(seen.interrupted, Some(Interrupt::UserReturned));
        let mut b = bench(silent, Arc::new(NoKernelLog), |p, _, _| {
            Ok(report(p, 100, 1, 1))
        });
        let seen = b.run(&a_run(true), CancelToken::new()).await.unwrap();
        assert_eq!(seen.mismatches, 1);
    }

    #[tokio::test]
    async fn run_cancelled_without_a_reason_is_not_clean() {
        let token = CancelToken::new();
        token.flag().store(true, Ordering::SeqCst);
        let mut b = LocalBench::new(hwd(), Arc::new(NoKernelLog), no_child());
        let result = b.run(&a_run(false), token.clone()).await;
        assert!(matches!(result, Err(BenchError::CutShort)), "{result:?}");

        // Evidence of an unstable setting is never thrown away.
        let mut b = bench(hwd(), Arc::new(NoKernelLog), |p, _, _| {
            Ok(report(p, 1, 1, 1))
        });
        let seen = b.run(&a_run(true), token).await.unwrap();
        assert_eq!(seen.mismatches, 1);
    }

    /// A log that does not answer until its sender is dropped.
    struct HungLog(Mutex<std::sync::mpsc::Receiver<()>>);

    impl KernelLog for HungLog {
        fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
            Ok(None)
        }
        fn errors_since(&self, _since: u64) -> Result<Vec<KernelError>, PlatformError> {
            let _ = self.0.lock().unwrap().recv();
            Ok(Vec::new())
        }
        fn boot_id(&self) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn a_log_that_never_answers_is_unreadable_not_awaited_forever() {
        let (release, wait) = std::sync::mpsc::channel();
        let mut b = bench(hwd(), Arc::new(HungLog(Mutex::new(wait))), |p, _, _| {
            Ok(report(p, 100, 1, 0))
        });
        b.kernel_log_timeout = Duration::from_millis(100);

        let looked = tokio::time::timeout(Duration::from_secs(10), b.errors_since(0)).await;
        let look = looked.expect("the look gives up by itself");
        assert!(matches!(look, Err(BenchError::KernelLog(_))), "{look:?}");

        // A run that saw nothing wrong is not passed on a log nobody read.
        let ran = tokio::time::timeout(
            Duration::from_secs(10),
            b.run(&a_run(true), CancelToken::new()),
        )
        .await
        .expect("the run gives up by itself");
        assert!(matches!(ran, Err(BenchError::KernelLog(_))), "{ran:?}");
        drop(release);
    }

    #[tokio::test]
    async fn unreadable_kernel_log_is_not_clean() {
        let broken = || log(Err(PlatformError::Io("denied".into())));
        let mut b = bench(hwd(), broken(), |p, _, _| Ok(report(p, 100, 1, 0)));
        let result = b.run(&a_run(true), CancelToken::new()).await;
        assert!(
            matches!(result, Err(BenchError::KernelLog(_))),
            "{result:?}"
        );
        let result = b.errors_since(0).await;
        assert!(
            matches!(result, Err(BenchError::KernelLog(_))),
            "{result:?}"
        );

        let mut b = bench(hwd(), broken(), |p, _, _| Ok(report(p, 100, 1, 1)));
        let seen = b.run(&a_run(true), CancelToken::new()).await.unwrap();
        assert_eq!(seen.mismatches, 1);
    }

    #[tokio::test]
    async fn dropping_a_run_stops_the_load() {
        let stopped = Arc::new(AtomicBool::new(false));
        let seen = stopped.clone();
        let mut b = bench(hwd(), Arc::new(NoKernelLog), move |p, _, stop| {
            let give_up = Instant::now() + Duration::from_secs(5);
            while Instant::now() < give_up {
                if stop.load(Ordering::SeqCst) {
                    seen.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(report(p, 1, 1, 0))
        });
        let token = CancelToken::new();

        let run = a_run(true);
        let cut =
            tokio::time::timeout(Duration::from_millis(100), b.run(&run, token.clone())).await;

        assert!(cut.is_err());
        let stop_seen = async {
            while !stopped.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(2), stop_seen)
            .await
            .expect("the load is told to stop");
        // The caller's token may serve later runs, so it stays as it was.
        assert!(!token.flag().load(Ordering::SeqCst));
    }
}
