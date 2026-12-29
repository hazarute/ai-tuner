//! A test bench that runs no load: it lets the simulated hardware live
//! through the time a run would take and reports what went wrong there.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aituner_ai::{BoxFuture, KernelErrorBrief, WindowSummary};
use aituner_brain::{
    BenchError, BenchRun, CancelToken, Clock, HwdClient, Interrupt, ManualClock, Observation,
    TestBench, summarize,
};
use aituner_hw_sim::{SimFault, SimHandle, SimLoad};
use aituner_platform::{KernelError, KernelErrorKind, PhysicalCore};
use aituner_schema::{KnobId, PatternKind};

/// The simulated machine as the bench sees it. Clones share everything, so a
/// test keeps one while the executor owns the other.
#[derive(Clone)]
pub struct SimBench(Arc<Inner>);

struct Inner {
    hwd: Arc<dyn HwdClient>,
    cores: Vec<PhysicalCore>,
    clock: Arc<ManualClock>,
    state: Mutex<State>,
}

struct State {
    sim: SimHandle,
    /// The time up to which the hardware has lived through.
    lived_to_ms: u64,
    /// Everything the kernel logged during this boot.
    log: Vec<KernelError>,
    crash_when: Option<(KnobId, i32)>,
    runs: Vec<BenchRun>,
    /// Counts the boots of the machine; the first is 0.
    boot: u32,
}

impl SimBench {
    pub fn new(
        sim: SimHandle,
        hwd: Arc<dyn HwdClient>,
        cores: Vec<PhysicalCore>,
        clock: Arc<ManualClock>,
    ) -> Self {
        let lived_to_ms = clock.now_unix_ms();
        Self(Arc::new(Inner {
            hwd,
            cores,
            clock,
            state: Mutex::new(State {
                sim,
                lived_to_ms,
                log: Vec::new(),
                crash_when: None,
                runs: Vec::new(),
                boot: 0,
            }),
        }))
    }

    /// The next run that starts with `knob` at `value` ends in a crash of the
    /// machine. Set it before the executor starts.
    pub fn crash_when(&self, knob: KnobId, value: i32) {
        self.state().crash_when = Some((knob, value));
    }

    /// Moves to the hardware of a new boot, after the daemon was started
    /// again. The new boot has logged nothing yet.
    pub fn set_handle(&self, sim: SimHandle) {
        let mut state = self.state();
        state.sim = sim;
        state.lived_to_ms = self.0.clock.now_unix_ms();
        state.log.clear();
        state.boot += 1;
    }

    /// Every run made so far.
    pub fn runs(&self) -> Vec<BenchRun> {
        self.state().runs.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The load of the machine during `run`, as the simulator knows it.
    pub fn load_of(&self, run: &BenchRun) -> SimLoad {
        let host = |cpu: u32| {
            let found = self
                .0
                .cores
                .iter()
                .position(|c| c.logical_cpus.contains(&cpu));
            u8::try_from(found.expect("the run names a cpu of a core"))
                .expect("a small core number")
        };
        match (run.load, run.kind, run.cpu) {
            (false, ..) | (_, PatternKind::Idle, _) => SimLoad::Idle,
            // The simulator knows one single-core load; a heavy one or a
            // transitions one on one core stresses that core as well.
            (
                _,
                PatternKind::CpuSingleCoreLight
                | PatternKind::CpuSingleCoreHeavy
                | PatternKind::CpuTransitions,
                Some(cpu),
            ) => SimLoad::SingleCoreLight { core: host(cpu) },
            _ => SimLoad::AllCoreHeavy,
        }
    }

    /// Lets the hardware live through the time since it last did, with
    /// nothing running, and logs what that causes.
    fn live_to_now(&self) {
        let now = self.0.clock.now_unix_ms();
        let mut state = self.state();
        let gap = now.saturating_sub(state.lived_to_ms);
        state.lived_to_ms = now;
        let faults = state
            .sim
            .step_faults(Duration::from_millis(gap), SimLoad::Idle);
        assert!(
            !faults.contains(&SimFault::Crash),
            "the simulated machine crashed with nothing running"
        );
        let logged = self.log_faults(&faults, now);
        state.log.extend(logged);
    }

    /// What the kernel would log for `faults`. A crash leaves no log.
    fn log_faults(&self, faults: &[SimFault], at_unix_ms: u64) -> Vec<KernelError> {
        faults
            .iter()
            .filter_map(|fault| match fault {
                SimFault::Mce { core } => {
                    let cpu = self.0.cores[usize::from(*core)].logical_cpus[0];
                    Some(KernelError {
                        kind: KernelErrorKind::Mce,
                        at_unix_ms,
                        line: format!("mce: [Hardware Error]: CPU {cpu}: Machine Check"),
                        cpu: Some(cpu),
                    })
                }
                SimFault::Crash => None,
            })
            .collect()
    }

    async fn crashes_now(&self) -> Result<bool, BenchError> {
        let Some((knob, value)) = self.state().crash_when.clone() else {
            return Ok(false);
        };
        let knobs = self.0.hwd.knobs().await.map_err(BenchError::Telemetry)?;
        Ok(knobs
            .iter()
            .any(|k| k.spec.id == knob && k.current == value))
    }

    async fn observe(&self, run: &BenchRun) -> Result<Observation, BenchError> {
        self.state().runs.push(run.clone());
        self.live_to_now();
        let seen = |kernel_errors: Vec<KernelError>, interrupted| Observation {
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
                kernel_errors: kernel_errors
                    .iter()
                    .map(|e| KernelErrorBrief {
                        kind: e.kind.clone(),
                        cpu: e.cpu,
                    })
                    .collect(),
            },
            kernel_errors,
            mismatches: 0,
            mismatch_cpus: Vec::new(),
            load_crash: None,
            interrupted,
        };
        if self.crashes_now().await? {
            return Ok(seen(Vec::new(), Some(Interrupt::Crashed)));
        }
        let faults = self
            .state()
            .sim
            .step_faults(run.duration, self.load_of(run));
        self.0.clock.advance(run.duration);
        let now = self.0.clock.now_unix_ms();
        self.state().lived_to_ms = now;
        if faults.contains(&SimFault::Crash) {
            return Ok(seen(Vec::new(), Some(Interrupt::Crashed)));
        }
        let errors = self.log_faults(&faults, now);
        self.state().log.extend(errors.clone());

        let samples = self
            .0
            .hwd
            .telemetry()
            .await
            .map_err(BenchError::Telemetry)?;
        let samples: Vec<_> = samples.into_iter().map(|s| (s.metric, s.value)).collect();
        let mut observation = seen(errors, None);
        observation.window.metrics = summarize(&samples);
        Ok(observation)
    }
}

impl TestBench for SimBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(self.observe(run))
    }

    fn boot_id(&self) -> Option<String> {
        Some(format!("sim-boot-{}", self.state().boot))
    }

    fn errors_since<'a>(
        &'a mut self,
        since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async move {
            self.live_to_now();
            let log = self.state().log.clone();
            Ok(log
                .into_iter()
                .filter(|e| e.at_unix_ms >= since_unix_ms)
                .collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use aituner_brain::SocketHwdClient;

    use super::*;
    use crate::executor::{START_MS, cores};
    use crate::support::{SimHwdOptions, start_sim_hwd};

    fn run(kind: PatternKind, cpu: Option<u32>, load: bool) -> BenchRun {
        BenchRun {
            phase_id: "p".into(),
            kind,
            cpu,
            period_ms: Some(1000),
            duration: Duration::from_secs(60),
            sampling: Duration::from_secs(1),
            metrics: Vec::new(),
            load,
        }
    }

    async fn bench() -> (tempfile::TempDir, crate::support::SimHwd, SimBench) {
        let dir = tempfile::tempdir().unwrap();
        let hwd = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
        let bench = SimBench::new(
            hwd.sim.clone(),
            Arc::new(SocketHwdClient::new(&hwd.socket)),
            cores(),
            Arc::new(ManualClock::new(START_MS)),
        );
        (dir, hwd, bench)
    }

    /// The simulator has one single-core load; every pattern on one core
    /// that is not the light one must still land on that core.
    #[tokio::test]
    async fn every_single_core_pattern_loads_its_core() {
        let (_dir, _hwd, bench) = bench().await;
        // Logical CPU 10 is the second thread of core 2.
        for kind in [
            PatternKind::CpuSingleCoreLight,
            PatternKind::CpuSingleCoreHeavy,
            PatternKind::CpuTransitions,
        ] {
            assert_eq!(
                bench.load_of(&run(kind, Some(10), true)),
                SimLoad::SingleCoreLight { core: 2 },
                "{kind:?}"
            );
        }
        assert_eq!(
            bench.load_of(&run(PatternKind::CpuAllCoreHeavy, None, true)),
            SimLoad::AllCoreHeavy
        );
        assert_eq!(
            bench.load_of(&run(PatternKind::CpuSingleCoreHeavy, Some(10), false)),
            SimLoad::Idle
        );
        assert_eq!(
            bench.load_of(&run(PatternKind::Idle, None, true)),
            SimLoad::Idle
        );
    }

    #[tokio::test]
    async fn a_new_handle_is_a_new_boot() {
        let (dir, hwd, bench) = bench().await;
        let first = bench.boot_id().expect("a boot id");
        assert_eq!(bench.boot_id().as_deref(), Some(first.as_str()));

        let hwd = crate::support::restart_sim_hwd(hwd, dir.path(), SimHwdOptions::default()).await;
        bench.set_handle(hwd.sim.clone());

        let second = bench.boot_id().expect("a boot id");
        assert_ne!(first, second);
    }
}
