//! Test doubles: a hardware daemon on simulated hardware run inside the test
//! process, a scripted test bench and a controllable user.

mod exec;
mod real_rig;
mod sim_bench;
mod strategy;

pub use exec::{CountingHwd, ExecHarness, run_until, spawn_executor};
pub use real_rig::{
    REAL_BOOST, REAL_BOOST_FACTORY, REAL_CO_CORES, REAL_EDC, REAL_PPT, REAL_PPT_FACTORY, REAL_TDC,
    REAL_TEMP, RealBench, RealCpu, RealCpuHandle, RealHwd, RealHwdOptions, RunFault,
    known_reference, known_reference_of, ppt_speed_pct, real_co_id, restart_real_hwd,
    start_real_hwd,
};
pub use sim_bench::SimBench;
pub use strategy::strategy_bot;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aituner_ai::{BoxFuture, WindowSummary};
use aituner_brain::{
    ActivitySource, AwakeLock, BenchError, BenchRun, CancelToken, Observation, TestBench,
};
use aituner_hw_api::{HwError, HwModule};
use aituner_hw_sim::{SimConfig, SimHandle, build};
use aituner_hwd::config::HwdConfig;
use aituner_hwd::core::Hwd;
use aituner_hwd::server::{Shared, bind, run_watchdog, serve};
use aituner_platform::{Activity, KernelError, NoKernelLog, PlatformError};
use aituner_schema::{Direction, KnobId, KnobSpec, Sample, ThermalLimit, Unit};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

/// Upper bound for the old daemon's connections to end.
const RELEASE_WAIT: Duration = Duration::from_secs(10);

pub struct SimHwdOptions {
    pub sim: SimConfig,
    pub heartbeat_timeout_s: u64,
    pub thermal_poll_s: u64,
    /// A fan curve point next to the simulated hardware.
    pub cooling: Option<Cooling>,
}

impl Default for SimHwdOptions {
    fn default() -> Self {
        Self {
            sim: SimConfig::default(),
            heartbeat_timeout_s: 90,
            thermal_poll_s: 1,
            cooling: None,
        }
    }
}

/// A running daemon: where it listens, its simulated hardware and its core.
pub struct SimHwd {
    pub socket: PathBuf,
    pub sim: SimHandle,
    pub hwd: Shared,
    tasks: Vec<JoinHandle<()>>,
}

/// Starts a daemon whose socket and state live under `dir`.
pub async fn start_sim_hwd(dir: &Path, opts: SimHwdOptions) -> SimHwd {
    let cfg = HwdConfig {
        socket_path: dir.join("hwd.sock"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        heartbeat_timeout_s: opts.heartbeat_timeout_s,
        thermal_poll_s: opts.thermal_poll_s,
        ..HwdConfig::default()
    };
    let (mut modules, sim) = build(&opts.sim);
    if let Some(cooling) = &opts.cooling {
        modules.push(Box::new(cooling.clone()));
    }
    let hwd = Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).expect("hwd starts");
    let hwd: Shared = Arc::new(Mutex::new(hwd));
    let listener = bind(&cfg.socket_path, cfg.socket_mode).expect("socket binds");

    let server = serve(listener, hwd.clone(), None, cfg.max_line_bytes);
    let watchdog = run_watchdog(hwd.clone(), Duration::from_secs(cfg.thermal_poll_s));
    let tasks = vec![
        tokio::spawn(async move {
            server.await.expect("the server runs");
        }),
        tokio::spawn(watchdog),
    ];
    SimHwd {
        socket: cfg.socket_path,
        sim,
        hwd,
        tasks,
    }
}

/// Kills `old` without a clean shutdown and starts a daemon on new simulated
/// hardware with the same state directory, as after a crash.
pub async fn restart_sim_hwd(old: SimHwd, dir: &Path, opts: SimHwdOptions) -> SimHwd {
    for task in &old.tasks {
        task.abort();
    }
    for task in old.tasks {
        let ended = task.await;
        assert!(
            ended.is_err_and(|e| e.is_cancelled()),
            "a daemon task ended by itself"
        );
    }
    // Connection tasks hold the core until their client has hung up.
    let released = async {
        while Arc::strong_count(&old.hwd) > 1 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(RELEASE_WAIT, released)
        .await
        .expect("the old core is released");
    drop(old.hwd);
    start_sim_hwd(dir, opts).await
}

/// The id of the knob of [`Cooling`].
pub const FAN: &str = "fan.test.pwm2_point1";
pub const FAN_FACTORY: i32 = 150;
/// The sensor of [`Cooling`], limited to 97 degrees.
const FAN_TEMP: &str = "fan.test.temp_c";

#[derive(Debug)]
struct CoolingState {
    value: i32,
    temp_c: f64,
    readable: bool,
}

/// One fan curve point, 150 from the factory, with its own sensor. Clones
/// share the state.
#[derive(Debug, Clone)]
pub struct Cooling(Arc<std::sync::Mutex<CoolingState>>);

impl Default for Cooling {
    fn default() -> Self {
        Self(Arc::new(std::sync::Mutex::new(CoolingState {
            value: FAN_FACTORY,
            temp_c: 50.0,
            readable: true,
        })))
    }
}

impl Cooling {
    pub fn set_temp(&self, temp_c: f64) {
        self.0.lock().unwrap().temp_c = temp_c;
    }

    pub fn set_readable(&self, readable: bool) {
        self.0.lock().unwrap().readable = readable;
    }
}

impl HwModule for Cooling {
    fn name(&self) -> &str {
        "test-fan"
    }
    fn hardware_id(&self) -> String {
        "test-fan".into()
    }
    fn real_hardware(&self) -> bool {
        false
    }
    fn writable(&self) -> bool {
        true
    }
    fn knobs(&self) -> Vec<KnobSpec> {
        vec![KnobSpec {
            id: FAN.parse().unwrap(),
            unit: Unit::Pwm,
            step: 1,
            hw_min: 0,
            hw_max: 255,
            safe_min: 64,
            safe_max: 255,
            max_delta_per_change: 64,
            stable_direction: Direction::Increase,
            min_margin_steps: 13,
            above_factory_requires_highest_performance: false,
            never_above_factory: false,
            factory_on_overheat: true,
            label: None,
            readback: true,
        }]
    }
    fn read_knob(&mut self, _id: &KnobId) -> Result<i32, HwError> {
        Ok(self.0.lock().unwrap().value)
    }
    fn write_knob(&mut self, _id: &KnobId, value: i32) -> Result<(), HwError> {
        self.0.lock().unwrap().value = value;
        Ok(())
    }
    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        let state = self.0.lock().unwrap();
        if !state.readable {
            return Err(HwError::Device("no sensor".into()));
        }
        Ok(vec![Sample {
            metric: FAN_TEMP.parse().unwrap(),
            value: state.temp_c,
        }])
    }
    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        vec![ThermalLimit {
            metric: FAN_TEMP.parse().unwrap(),
            max_c: 97.0,
        }]
    }
}

type RunHook = Box<dyn FnMut(&BenchRun) + Send>;
type LookHook = Box<dyn FnMut(&[KernelError]) + Send>;

/// A test bench that answers from a script and records what it was asked.
///
/// It is boxed and handed away, so set it up first and keep the shared
/// handles.
#[derive(Default)]
pub struct ScriptedBench {
    results: VecDeque<Result<Observation, BenchError>>,
    errors: VecDeque<Result<Vec<KernelError>, BenchError>>,
    log: Arc<std::sync::Mutex<Vec<KernelError>>>,
    runs: Arc<std::sync::Mutex<Vec<BenchRun>>>,
    hook: Option<RunHook>,
    look_hook: Option<LookHook>,
    boot: Option<String>,
}

impl ScriptedBench {
    /// Answers the next runs with `results`, then with clean windows.
    pub fn new(results: Vec<Result<Observation, BenchError>>) -> Self {
        Self {
            results: results.into(),
            ..Self::default()
        }
    }

    /// The runs made so far.
    pub fn runs(&self) -> Arc<std::sync::Mutex<Vec<BenchRun>>> {
        self.runs.clone()
    }

    /// The kernel log: what `errors_since` finds when no answer is queued.
    pub fn log(&self) -> Arc<std::sync::Mutex<Vec<KernelError>>> {
        self.log.clone()
    }

    /// Queues an answer for `errors_since`.
    pub fn push_errors_since(&mut self, answer: Result<Vec<KernelError>, BenchError>) {
        self.errors.push_back(answer);
    }

    /// Says the computer is in the boot called `id`.
    pub fn set_boot(&mut self, id: &str) {
        self.boot = Some(id.into());
    }

    /// Calls `hook` on every look at the log, with what it found, before that
    /// is returned: what the hook logs, this look misses.
    pub fn on_look(&mut self, hook: LookHook) {
        self.look_hook = Some(hook);
    }

    /// Calls `hook` during every run, before its result is returned.
    pub fn on_run(&mut self, hook: RunHook) {
        self.hook = Some(hook);
    }
}

/// What a run without anything remarkable shows.
pub fn clean_observation(run: &BenchRun) -> Observation {
    Observation {
        window: WindowSummary {
            phase_id: run.phase_id.clone(),
            pattern: run.kind,
            cpu: run.cpu,
            minutes: u32::try_from(run.duration.as_secs() / 60).unwrap_or(u32::MAX),
            load: run.load,
            busy_minutes: None,
            core_busy_minutes: Vec::new(),
            metrics: Vec::new(),
            iterations_per_s: if run.load { 1.0 } else { 0.0 },
            mismatches: 0,
            load_crashed: false,
            kernel_errors: Vec::new(),
        },
        kernel_errors: Vec::new(),
        mismatches: 0,
        mismatch_cpus: Vec::new(),
        load_crash: None,
        interrupted: None,
    }
}

impl TestBench for ScriptedBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(async move {
            self.runs.lock().unwrap().push(run.clone());
            if let Some(hook) = &mut self.hook {
                hook(run);
            }
            // A real run takes time, during which it can be cancelled.
            tokio::task::yield_now().await;
            self.results.pop_front().unwrap_or_else(|| {
                Ok(Observation {
                    interrupted: cancel.reason(),
                    ..clean_observation(run)
                })
            })
        })
    }

    fn errors_since<'a>(
        &'a mut self,
        since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async move {
            let answer = self.errors.pop_front().unwrap_or_else(|| {
                let mut found = self.log.lock().unwrap().clone();
                found.retain(|e| e.at_unix_ms >= since_unix_ms);
                Ok(found)
            });
            if let (Some(hook), Ok(found)) = (&mut self.look_hook, &answer) {
                hook(found);
            }
            answer
        })
    }

    fn boot_id(&self) -> Option<String> {
        self.boot.clone()
    }
}

/// The user's activity, set by the test.
pub struct FakeActivity(watch::Sender<Activity>);

impl FakeActivity {
    pub fn new(now: Activity) -> Self {
        Self(watch::Sender::new(now))
    }

    pub fn set(&self, now: Activity) {
        self.0.send_replace(now);
    }

    /// How many receivers are still listening.
    pub fn listeners(&self) -> usize {
        self.0.receiver_count()
    }
}

impl FakeActivity {
    /// Whether the brain waits for nothing but the user, so that a test may let
    /// the time go on. It listens while it waits for them to leave. Where they
    /// are away, only a clock that stands still for long tells: a step of the
    /// brain takes its time on a busy computer, and would lose the pause to it.
    pub async fn is_waited_for(&self, clock: &dyn aituner_brain::Clock) -> bool {
        const LOOK: Duration = Duration::from_millis(4);
        const STANDS_STILL: u32 = 100;
        let before = clock.now_unix_ms();
        for _ in 0..STANDS_STILL {
            tokio::time::sleep(LOOK).await;
            if clock.now_unix_ms() != before {
                return false;
            }
            let here = matches!(*self.0.borrow(), Activity::Active);
            if here && self.listeners() > 0 {
                return true;
            }
        }
        true
    }
}

impl ActivitySource for FakeActivity {
    fn subscribe(&self) -> watch::Receiver<Activity> {
        self.0.subscribe()
    }
}

/// An awake lock that counts how often it was taken and how many are held.
#[derive(Default)]
pub struct FakeAwake {
    taken: AtomicUsize,
    held: Arc<AtomicUsize>,
    on_release: Arc<std::sync::Mutex<Option<ReleaseHook>>>,
}

type ReleaseHook = Box<dyn Fn() + Send>;

impl FakeAwake {
    pub fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }

    /// Calls `hook` each time the computer may sleep again.
    pub fn on_release(&self, hook: ReleaseHook) {
        *self.on_release.lock().unwrap() = Some(hook);
    }

    pub fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }
}

struct Held(Arc<AtomicUsize>, Arc<std::sync::Mutex<Option<ReleaseHook>>>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
        if let Some(hook) = &*self.1.lock().unwrap() {
            hook();
        }
    }
}

impl AwakeLock for FakeAwake {
    fn acquire<'a>(&'a self, _why: &'a str) -> BoxFuture<'a, Result<Box<dyn Send>, PlatformError>> {
        Box::pin(async move {
            self.taken.fetch_add(1, Ordering::SeqCst);
            self.held.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Held(self.held.clone(), self.on_release.clone())) as Box<dyn Send>)
        })
    }
}
