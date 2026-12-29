//! Reusable real-hardware test rig for brain integration tests.
//!
//! Provides a [`RealCpu`] module (`real_hardware() == true`) with 8 CO knobs,
//! boost, PPT, TDC, EDC and temperature limits matching the real Ryzen specs,
//! plus a [`RealBench`] whose speed follows PPT and which can inject crashes,
//! mismatches, kernel errors or cuts on chosen runs.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aituner_ai::{BoxFuture, KernelErrorBrief, MetricSummary, WindowSummary};
use aituner_brain::{
    BenchError, BenchRun, CancelToken, Clock as _, Interrupt, LoadCrash, ManualClock, Observation,
    SpeedReference, TestBench,
};
use aituner_hw_api::{HwError, HwModule};
use aituner_hwd::config::HwdConfig;
use aituner_hwd::core::Hwd;
use aituner_hwd::server::{Shared, bind, run_watchdog, serve};
use aituner_platform::{BootScan, KernelError, KernelLog, PlatformError};
use aituner_schema::{Direction, KnobId, KnobSpec, MetricId, Sample, ThermalLimit, Unit};
use tokio::task::JoinHandle;

use super::{Cooling, FAN, FAN_FACTORY, RELEASE_WAIT};

pub const REAL_CO_CORES: u8 = 8;
pub const REAL_BOOST: &str = "cpu.boost_limit_mhz";
pub const REAL_PPT: &str = "cpu.ppt_w";
pub const REAL_TDC: &str = "cpu.tdc_a";
pub const REAL_EDC: &str = "cpu.edc_a";
pub const REAL_TEMP: &str = "cpu.temp_limit_c";

pub const REAL_BOOST_FACTORY: i32 = 5550;
pub const REAL_PPT_FACTORY: i32 = 1000;
pub const REAL_TDC_FACTORY: i32 = 1000;
pub const REAL_EDC_FACTORY: i32 = 1000;
pub const REAL_TEMP_FACTORY: i32 = 95;

fn kid(s: &str) -> KnobId {
    s.parse().expect("valid test knob id")
}

fn mid(s: &str) -> MetricId {
    s.parse().expect("valid test metric id")
}

pub fn real_co_id(core: u8) -> KnobId {
    kid(&format!("cpu.co.core{core}"))
}

fn real_specs() -> Vec<(KnobSpec, i32)> {
    let mut out = Vec::new();
    for c in 0..REAL_CO_CORES {
        out.push((
            KnobSpec {
                id: real_co_id(c),
                unit: Unit::Step,
                step: 1,
                hw_min: -50,
                hw_max: 30,
                safe_min: -40,
                safe_max: 10,
                max_delta_per_change: 5,
                stable_direction: Direction::Increase,
                min_margin_steps: 3,
                above_factory_requires_highest_performance: false,
                never_above_factory: false,
                factory_on_overheat: false,
                label: Some(format!("core {c} (CCD 0, slot {c})")),
                readback: true,
            },
            0,
        ));
    }
    out.push((
        KnobSpec {
            id: kid(REAL_BOOST),
            unit: Unit::Mhz,
            step: 25,
            hw_min: 2000,
            hw_max: 6500,
            safe_min: 3000,
            safe_max: 6500,
            max_delta_per_change: 25,
            stable_direction: Direction::Decrease,
            min_margin_steps: 2,
            above_factory_requires_highest_performance: true,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
            readback: true,
        },
        REAL_BOOST_FACTORY,
    ));
    let pm = [
        (REAL_PPT, Unit::Watt, 10, 45, 25, 5, REAL_PPT_FACTORY),
        (REAL_TDC, Unit::Ampere, 10, 30, 15, 5, REAL_TDC_FACTORY),
        (REAL_EDC, Unit::Ampere, 10, 45, 20, 5, REAL_EDC_FACTORY),
        (REAL_TEMP, Unit::Celsius, 40, 60, 5, 2, REAL_TEMP_FACTORY),
    ];
    for (name, unit, hw_min, safe_min, max_delta, margin, factory) in pm {
        out.push((
            KnobSpec {
                id: kid(name),
                unit,
                step: 1,
                hw_min,
                hw_max: factory,
                safe_min,
                safe_max: factory,
                max_delta_per_change: max_delta,
                stable_direction: Direction::Decrease,
                min_margin_steps: margin,
                above_factory_requires_highest_performance: false,
                never_above_factory: true,
                factory_on_overheat: false,
                label: None,
                readback: true,
            },
            factory,
        ));
    }
    out
}

/// The speed of this computer at factory values as measured in the boot the
/// bench starts in, with runs of a minute: for a test that is not about it.
pub fn known_reference() -> SpeedReference {
    SpeedReference {
        boot: Some("boot-0".into()),
        factory: real_specs().into_iter().map(|(s, f)| (s.id, f)).collect(),
        cooling: BTreeMap::new(),
        duration_s: 60,
        all_core: ppt_speed_pct(REAL_PPT_FACTORY),
        single_core: ppt_speed_pct(REAL_PPT_FACTORY),
    }
}

/// [`known_reference`] of the computer of `hwd`, which may have a fan.
pub async fn known_reference_of(hwd: &RealHwd) -> SpeedReference {
    let mut reference = known_reference();
    let knobs = hwd.hwd.lock().await.knobs();
    if let Some(fan) = knobs.iter().find(|k| k.spec.id == kid(FAN)) {
        // A slow one is put to factory for it.
        reference.cooling.insert(kid(FAN), fan.lkg.max(FAN_FACTORY));
    }
    reference
}

struct RealCpuState {
    knobs: BTreeMap<KnobId, i32>,
    factory: BTreeMap<KnobId, i32>,
    metrics: BTreeMap<MetricId, f64>,
    specs: Vec<KnobSpec>,
    hardware_id: String,
    hide_co: bool,
    hide_boost: bool,
    hide_knob: Option<String>,
    fail_writes: bool,
    fail_next_write: bool,
    /// How often the computer has started again.
    boots: u32,
}

fn lock_state<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shared handle to a [`RealCpu`] module.
#[derive(Clone)]
pub struct RealCpuHandle(Arc<Mutex<RealCpuState>>);

impl RealCpuHandle {
    pub fn value(&self, knob: &KnobId) -> i32 {
        let st = lock_state(&self.0);
        *st.knobs
            .get(knob)
            .unwrap_or_else(|| panic!("real test cpu has no knob {knob}"))
    }

    pub fn value_of(&self, knob: &str) -> i32 {
        self.value(&kid(knob))
    }

    pub fn set_value(&self, knob: &str, value: i32) {
        let id = kid(knob);
        let mut st = lock_state(&self.0);
        assert!(st.knobs.contains_key(&id), "unknown knob {id}");
        st.knobs.insert(id, value);
    }

    pub fn set_metric(&self, metric: &str, value: f64) {
        let id = mid(metric);
        lock_state(&self.0).metrics.insert(id, value);
    }

    pub fn reset_to_factory(&self) {
        let mut st = lock_state(&self.0);
        st.knobs = st.factory.clone();
    }

    pub fn hide_co(&self, hidden: bool) {
        lock_state(&self.0).hide_co = hidden;
    }

    pub fn hide_boost(&self, hidden: bool) {
        lock_state(&self.0).hide_boost = hidden;
    }

    pub fn set_fail_writes(&self, fail: bool) {
        lock_state(&self.0).fail_writes = fail;
    }

    /// The next write fails, and those after it go through.
    pub fn fail_next_write(&self) {
        lock_state(&self.0).fail_next_write = true;
    }
}

/// Hardware module claiming `real_hardware() == true` with 8 CO knobs, boost,
/// PPT, TDC, EDC and temperature limits.
#[derive(Clone)]
pub struct RealCpu(Arc<Mutex<RealCpuState>>);

impl RealCpu {
    pub fn new(hardware_id: impl Into<String>) -> (Self, RealCpuHandle) {
        let defs = real_specs();
        let specs: Vec<KnobSpec> = defs.iter().map(|(s, _)| s.clone()).collect();
        let factory: BTreeMap<KnobId, i32> = defs.into_iter().map(|(s, f)| (s.id, f)).collect();
        let mut metrics = BTreeMap::new();
        metrics.insert(mid("cpu.temp_c"), 55.0);
        metrics.insert(mid("cpu.package_w"), 60.0);
        for c in 0..REAL_CO_CORES {
            metrics.insert(mid(&format!("cpu.core{c}.freq_mhz")), 5200.0);
        }
        let inner = Arc::new(Mutex::new(RealCpuState {
            knobs: factory.clone(),
            factory,
            metrics,
            specs,
            hardware_id: hardware_id.into(),
            hide_co: false,
            hide_boost: false,
            hide_knob: None,
            fail_writes: false,
            boots: 0,
            fail_next_write: false,
        }));
        (Self(Arc::clone(&inner)), RealCpuHandle(inner))
    }

    pub fn handle(&self) -> RealCpuHandle {
        RealCpuHandle(Arc::clone(&self.0))
    }
}

impl HwModule for RealCpu {
    fn name(&self) -> &str {
        "test-real-cpu"
    }

    fn hardware_id(&self) -> String {
        lock_state(&self.0).hardware_id.clone()
    }

    fn real_hardware(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        true
    }

    fn knobs(&self) -> Vec<KnobSpec> {
        let st = lock_state(&self.0);
        st.specs
            .iter()
            .filter(|s| {
                !(st.hide_co && s.id.as_str().starts_with("cpu.co."))
                    && !(st.hide_boost && s.id.as_str() == REAL_BOOST)
                    && st.hide_knob.as_deref() != Some(s.id.as_str())
            })
            .cloned()
            .collect()
    }

    fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
        let st = lock_state(&self.0);
        st.knobs
            .get(id)
            .copied()
            .ok_or_else(|| HwError::UnknownKnob(id.clone()))
    }

    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
        let mut st = lock_state(&self.0);
        if std::mem::take(&mut st.fail_next_write) || st.fail_writes {
            return Err(HwError::Device("test write failure".into()));
        }
        let spec = st
            .specs
            .iter()
            .find(|s| &s.id == id)
            .ok_or_else(|| HwError::UnknownKnob(id.clone()))?;
        if value < spec.hw_min || value > spec.hw_max {
            return Err(HwError::Device(format!(
                "{value} outside hardware range {}..={} of {id}",
                spec.hw_min, spec.hw_max
            )));
        }
        st.knobs.insert(id.clone(), value);
        Ok(())
    }

    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        let st = lock_state(&self.0);
        Ok(st
            .metrics
            .iter()
            .map(|(metric, &value)| Sample {
                metric: metric.clone(),
                value,
            })
            .collect())
    }

    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        vec![ThermalLimit {
            metric: mid("cpu.temp_c"),
            max_c: 95.0,
        }]
    }
}

pub struct RealHwdOptions {
    pub hardware_id: String,
    pub heartbeat_timeout_s: u64,
    pub thermal_poll_s: u64,
    pub boot_loop_window_s: u64,
    pub hide_co: bool,
    pub hide_boost: bool,
    /// One knob that this start of the daemon does not have.
    pub hide_knob: Option<String>,
    /// A fan curve point next to the CPU.
    pub cooling: Option<Cooling>,
    /// The boot as this daemon can tell it. `None` is also the daemon of the
    /// previous version: each start that follows no shutdown is a crash to it.
    pub boot: Option<String>,
}

/// The kernel's log as a daemon of this boot sees it, without errors.
struct BootLog(Option<String>);

impl KernelLog for BootLog {
    fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
        Ok(None)
    }

    fn errors_since(&self, _since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError> {
        Ok(Vec::new())
    }

    fn boot_id(&self) -> Option<String> {
        self.0.clone()
    }
}

impl Default for RealHwdOptions {
    fn default() -> Self {
        Self {
            hardware_id: "test-real-cpu".into(),
            heartbeat_timeout_s: 90,
            thermal_poll_s: 1,
            boot_loop_window_s: 0,
            hide_co: false,
            hide_boost: false,
            hide_knob: None,
            cooling: None,
            boot: None,
        }
    }
}

/// An in-process `hwd` backed by [`RealCpu`].
pub struct RealHwd {
    pub socket: PathBuf,
    pub cpu: RealCpuHandle,
    pub hwd: Shared,
    tasks: Vec<JoinHandle<()>>,
}

pub async fn start_real_hwd(dir: &Path, opts: RealHwdOptions) -> RealHwd {
    let cfg = HwdConfig {
        socket_path: dir.join("hwd.sock"),
        state_dir: dir.join("state"),
        runtime_dir: dir.join("run"),
        heartbeat_timeout_s: opts.heartbeat_timeout_s,
        thermal_poll_s: opts.thermal_poll_s,
        boot_loop_window_s: opts.boot_loop_window_s,
        ..HwdConfig::default()
    };
    let (module, cpu) = RealCpu::new(opts.hardware_id);
    cpu.hide_co(opts.hide_co);
    cpu.hide_boost(opts.hide_boost);
    lock_state(&cpu.0).hide_knob = opts.hide_knob;
    let mut modules: Vec<Box<dyn HwModule>> = vec![Box::new(module)];
    if let Some(cooling) = opts.cooling {
        modules.push(Box::new(cooling));
    }
    let log = BootLog(opts.boot);
    let hwd = Hwd::start(&cfg, modules, &log, Instant::now()).expect("real hwd starts");
    let hwd: Shared = Arc::new(tokio::sync::Mutex::new(hwd));
    let listener = bind(&cfg.socket_path, cfg.socket_mode).expect("socket binds");

    let server = serve(listener, hwd.clone(), None, cfg.max_line_bytes);
    let watchdog = run_watchdog(hwd.clone(), Duration::from_secs(cfg.thermal_poll_s));
    let tasks = vec![
        tokio::spawn(async move {
            server.await.expect("the server runs");
        }),
        tokio::spawn(watchdog),
    ];
    RealHwd {
        socket: cfg.socket_path,
        cpu,
        hwd,
        tasks,
    }
}

/// Stops `old` abruptly and starts a new daemon on the same state directory,
/// as after a crash reboot: a [`RealBench`] on its CPU is in the next boot.
pub async fn restart_real_hwd(old: RealHwd, dir: &Path, opts: RealHwdOptions) -> RealHwd {
    let boots = lock_state(&old.cpu.0).boots + 1;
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
    let released = async {
        while Arc::strong_count(&old.hwd) > 1 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(RELEASE_WAIT, released)
        .await
        .expect("the old core is released");
    drop(old.hwd);
    let new = start_real_hwd(dir, opts).await;
    lock_state(&new.cpu.0).boots = boots;
    new
}

/// Speed percentage as a function of PPT (watts):
/// 1000 → 100 %, 90 → 79 %, 65 → 64 %, 45 → 50 %, linearly interpolated
/// between anchor points and clamped outside `[45, 1000]`.
pub fn ppt_speed_pct(ppt_w: i32) -> f64 {
    const ANCHORS: [(f64, f64); 4] = [(45.0, 50.0), (65.0, 64.0), (90.0, 79.0), (1000.0, 100.0)];
    let x = f64::from(ppt_w);
    if x <= ANCHORS[0].0 {
        return ANCHORS[0].1;
    }
    for pair in ANCHORS.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        if x <= x1 {
            let t = (x - x0) / (x1 - x0);
            return y0 + t * (y1 - y0);
        }
    }
    ANCHORS[ANCHORS.len() - 1].1
}

/// Fault that [`RealBench`] can inject on a chosen run.
#[derive(Debug, Clone)]
pub enum RunFault {
    Crash,
    Mismatch {
        count: u64,
        cpus: Vec<u32>,
    },
    /// The load itself crashes, on that CPU if one is known, with these
    /// errors in the log beside it.
    LoadCrash(Option<u32>, Vec<KernelError>),
    Kernel(KernelError),
    Cut(Interrupt),
    /// The user comes back this long after the run began.
    ReturnedAfter(Duration),
    /// The computer is suspended for `slept` after the run went on for `ran`,
    /// and it is the user who wakes it.
    WokenByTheUser {
        ran: Duration,
        slept: Duration,
    },
    Error(String),
}

type FaultHook = Box<dyn FnMut(usize, &BenchRun, &RealCpuHandle) -> Option<RunFault> + Send>;
type RunHook = Box<dyn FnMut(usize, &BenchRun) + Send>;
type LogHook = Box<dyn FnMut(&RealCpuHandle) -> bool + Send>;
type WindowHook = Box<dyn FnMut(&RealCpuHandle, &mut WindowSummary) + Send>;

/// What a [`RealBench`] says of the boot.
enum Boot {
    /// That of its CPU, which starts again with [`restart_real_hwd`].
    OfTheCpu,
    Known(String),
    Unknown,
}

struct RealBenchState {
    cpu: RealCpuHandle,
    clock: Option<Arc<ManualClock>>,
    runs: Vec<BenchRun>,
    log: Vec<KernelError>,
    faults_at: BTreeMap<usize, VecDeque<RunFault>>,
    fault_hook: Option<FaultHook>,
    run_hook: Option<RunHook>,
    log_hook: Option<LogHook>,
    window_hook: Option<WindowHook>,
    boot: Boot,
    clock_mhz: Option<f64>,
}

/// Test bench whose speed follows PPT and which can crash, mismatch, emit
/// kernel errors or be cut at a chosen run.
#[derive(Clone)]
pub struct RealBench(Arc<Mutex<RealBenchState>>);

impl RealBench {
    pub fn new(cpu: RealCpuHandle, clock: Option<Arc<ManualClock>>) -> Self {
        Self(Arc::new(Mutex::new(RealBenchState {
            cpu,
            clock,
            runs: Vec::new(),
            log: Vec::new(),
            faults_at: BTreeMap::new(),
            fault_hook: None,
            run_hook: None,
            log_hook: None,
            window_hook: None,
            boot: Boot::OfTheCpu,
            clock_mhz: None,
        })))
    }

    pub fn set_cpu(&self, cpu: RealCpuHandle) {
        lock_state(&self.0).cpu = cpu;
    }

    pub fn set_boot(&self, id: &str) {
        lock_state(&self.0).boot = Boot::Known(id.into());
    }

    /// The boot cannot be told any more.
    pub fn forget_boot(&self) {
        lock_state(&self.0).boot = Boot::Unknown;
    }

    pub fn set_clock_mhz(&self, mhz: Option<f64>) {
        lock_state(&self.0).clock_mhz = mhz;
    }

    /// Injects `fault` on the 0-based `run_index`.
    pub fn fault_at(&self, run_index: usize, fault: RunFault) {
        lock_state(&self.0)
            .faults_at
            .entry(run_index)
            .or_default()
            .push_back(fault);
    }

    /// Dynamic fault predicate called with `(0-based run index, run, cpu)`.
    pub fn on_fault(&self, hook: FaultHook) {
        lock_state(&self.0).fault_hook = Some(hook);
    }

    pub fn on_run(&self, hook: RunHook) {
        lock_state(&self.0).run_hook = Some(hook);
    }

    /// The log of hardware errors cannot be read where `hook` says so.
    pub fn on_log(&self, hook: LogHook) {
        lock_state(&self.0).log_hook = Some(hook);
    }

    /// `hook` changes what a run shows before it is handed on.
    pub fn on_window(&self, hook: WindowHook) {
        lock_state(&self.0).window_hook = Some(hook);
    }

    /// The computer is as fast at any limit as at factory: for a test of low
    /// limits that is not about their speed.
    pub fn never_slower(&self) {
        self.on_window(Box::new(|_, window| {
            if window.load {
                window.iterations_per_s = ppt_speed_pct(REAL_PPT_FACTORY);
            }
        }));
    }

    pub fn push_error(&self, error: KernelError) {
        lock_state(&self.0).log.push(error);
    }

    pub fn clear_log(&self) {
        lock_state(&self.0).log.clear();
    }

    pub fn runs(&self) -> Vec<BenchRun> {
        lock_state(&self.0).runs.clone()
    }
}

impl TestBench for RealBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(async move {
            let (speed, clock, fault, clock_mhz) = {
                let mut st = lock_state(&self.0);
                let index = st.runs.len();
                st.runs.push(run.clone());
                if let Some(hook) = &mut st.run_hook {
                    hook(index, run);
                }
                let cpu = st.cpu.clone();
                let ppt = cpu.value_of(REAL_PPT);
                let speed = if run.load { ppt_speed_pct(ppt) } else { 0.0 };
                let fault = st
                    .faults_at
                    .get_mut(&index)
                    .and_then(VecDeque::pop_front)
                    .or_else(|| {
                        st.fault_hook
                            .as_mut()
                            .and_then(|hook| hook(index, run, &cpu))
                    });
                (speed, st.clock.clone(), fault, st.clock_mhz)
            };
            tokio::task::yield_now().await;
            // An observation ends where it is cancelled, as on the real bench.
            let watched = clock.as_ref().filter(|_| !run.load && fault.is_none());
            if let Some(clock) = watched {
                let end = clock.now_unix_ms() + run.duration.as_millis() as u64;
                while cancel.reason().is_none() {
                    let before = clock.now_unix_ms();
                    if before >= end {
                        break;
                    }
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                    // Whoever counts the use meanwhile moves the time too.
                    if clock.now_unix_ms() == before && cancel.reason().is_none() {
                        clock.advance(Duration::from_millis((end - before).min(30_000)));
                    }
                }
            } else if let Some(clock) = clock {
                clock.advance(match &fault {
                    Some(RunFault::ReturnedAfter(ran)) => *ran,
                    Some(RunFault::WokenByTheUser { ran, slept }) => {
                        clock.suspend(*slept);
                        *ran
                    }
                    _ => run.duration,
                });
            }
            let metrics = match (run.cpu, clock_mhz) {
                (Some(cpu), Some(p95)) => vec![MetricSummary {
                    metric: mid(&format!("cpu.core{cpu}.freq_mhz")),
                    min: p95,
                    avg: p95,
                    max: p95,
                    p95,
                }],
                _ => Vec::new(),
            };
            let mut obs = Observation {
                window: WindowSummary {
                    phase_id: run.phase_id.clone(),
                    pattern: run.kind,
                    cpu: run.cpu,
                    minutes: u32::try_from(run.duration.as_secs() / 60).unwrap_or(u32::MAX),
                    load: run.load,
                    busy_minutes: None,
                    core_busy_minutes: Vec::new(),
                    metrics,
                    iterations_per_s: speed,
                    mismatches: 0,
                    load_crashed: false,
                    kernel_errors: Vec::new(),
                },
                kernel_errors: Vec::new(),
                mismatches: 0,
                mismatch_cpus: Vec::new(),
                load_crash: None,
                interrupted: cancel.reason(),
            };
            {
                let mut st = lock_state(&self.0);
                let cpu = st.cpu.clone();
                if let Some(hook) = &mut st.window_hook {
                    hook(&cpu, &mut obs.window);
                }
            }
            match fault {
                None => Ok(obs),
                Some(RunFault::Crash) => {
                    obs.interrupted = Some(Interrupt::Crashed);
                    Ok(obs)
                }
                Some(RunFault::Mismatch { count, cpus }) => {
                    obs.mismatches = count;
                    obs.mismatch_cpus = cpus;
                    obs.window.mismatches = count;
                    Ok(obs)
                }
                Some(RunFault::LoadCrash(cpu, errors)) => {
                    lock_state(&self.0).log.extend(errors.clone());
                    obs.kernel_errors = errors;
                    obs.load_crash = Some(LoadCrash { cpu });
                    obs.window.load_crashed = true;
                    Ok(obs)
                }
                Some(RunFault::Kernel(err)) => {
                    lock_state(&self.0).log.push(err.clone());
                    // The real bench puts it into both, too.
                    obs.window.kernel_errors.push(KernelErrorBrief {
                        kind: err.kind.clone(),
                        cpu: err.cpu,
                    });
                    obs.kernel_errors.push(err);
                    Ok(obs)
                }
                Some(RunFault::Cut(reason)) => {
                    obs.interrupted = Some(reason);
                    Ok(obs)
                }
                Some(RunFault::ReturnedAfter(_) | RunFault::WokenByTheUser { .. }) => {
                    obs.interrupted = Some(Interrupt::UserReturned);
                    Ok(obs)
                }
                Some(RunFault::Error(msg)) => Err(BenchError::KernelLog(PlatformError::Io(msg))),
            }
        })
    }

    fn errors_since<'a>(
        &'a mut self,
        since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async move {
            let mut st = lock_state(&self.0);
            let cpu = st.cpu.clone();
            if st.log_hook.as_mut().is_some_and(|hook| hook(&cpu)) {
                return Err(BenchError::KernelLog(PlatformError::Io("no log".into())));
            }
            let mut found = st.log.clone();
            found.retain(|e| e.at_unix_ms >= since_unix_ms);
            Ok(found)
        })
    }

    fn boot_id(&self) -> Option<String> {
        let st = lock_state(&self.0);
        match &st.boot {
            Boot::OfTheCpu => Some(format!("boot-{}", lock_state(&st.cpu.0).boots)),
            Boot::Known(id) => Some(id.clone()),
            Boot::Unknown => None,
        }
    }
}
