//! The whole tuning loop on simulated hardware, with a scripted strategy
//! where the language model would be. Time is a manual clock; only the
//! daemon runs on real time.

use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_brain::{BenchRun, Command, ExecOutcome, IdleGate, SocketHwdClient};
use aituner_hw_sim::SimConfig;
use aituner_platform::{Activity, PhysicalCore};
use aituner_schema::{EventKind, Goal, KnobId, PatternKind, Stage, TestMode};

use crate::executor::{C0, Parts, Rig, until, until_planned};
use crate::support::{
    CountingHwd, ExecHarness, FakeActivity, FakeAwake, SimBench, SimHwd, SimHwdOptions,
    restart_sim_hwd, strategy_bot,
};

/// One core, whose curve-optimizer values below `threshold` are unstable.
/// The simulator is seeded, so every run of a test sees the same faults.
fn hardware(threshold: i32) -> SimHwdOptions {
    SimHwdOptions {
        sim: SimConfig {
            cpu_cores: 1,
            gpu: false,
            instability_threshold: vec![threshold],
            seed: 7,
            ..SimConfig::default()
        },
        ..SimHwdOptions::default()
    }
}

fn one_core() -> Vec<PhysicalCore> {
    vec![PhysicalCore {
        index: 0,
        logical_cpus: vec![0],
        package: 0,
        core_id: 0,
        l3_id: None,
    }]
}

fn start(goal: Goal) -> Command {
    Command::Start {
        goal,
        test_mode: TestMode::IdleOnly,
    }
}

/// A user who stays away, a machine of one simulated core and the strategy
/// as the model. `calls` counts what the brain asks of the daemon.
struct Lab {
    rig: Rig,
    hwd: SimHwd,
    bench: SimBench,
    calls: Arc<CountingHwd>,
    user: Arc<FakeActivity>,
}

impl Lab {
    async fn new(threshold: i32) -> Self {
        let (rig, hwd) = Rig::with_hardware(strategy_bot(), hardware(threshold)).await;
        let client = Arc::new(SocketHwdClient::new(&hwd.socket));
        Self {
            bench: SimBench::new(
                hwd.sim.clone(),
                client.clone(),
                one_core(),
                rig.clock.clone(),
            ),
            calls: Arc::new(CountingHwd::new(client)),
            user: Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
            rig,
            hwd,
        }
    }

    fn spawn(&self) -> ExecHarness {
        self.rig.spawn(Parts {
            hwd: self.calls.clone(),
            bench: Box::new(self.bench.clone()),
            gate: Some(IdleGate::new(
                self.user.clone(),
                Arc::new(FakeAwake::default()),
            )),
            cores: one_core(),
            ..self.rig.parts(&self.hwd)
        })
    }

    /// What the daemon holds as last known good for core 0.
    async fn lkg(&self) -> i32 {
        let knobs = self.hwd.hwd.lock().await.knobs();
        knobs.iter().find(|k| k.spec.id.as_str() == C0).unwrap().lkg
    }

    /// Every value the daemon has kept, in order.
    async fn promoted(&self) -> Vec<i32> {
        let events = self.hwd.hwd.lock().await.events_since(0);
        let core0: KnobId = C0.parse().unwrap();
        events
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::CandidatePromoted { values } => values.get(&core0).copied(),
                _ => None,
            })
            .collect()
    }

    /// Runs the loop until it is watching the finished plan.
    async fn tune(&self, goal: Goal) -> ExecHarness {
        let mut h = self.spawn();
        h.send(start(goal)).await;
        until_planned(&mut h).await;
        h
    }
}

fn passed(values: &[i32]) -> Vec<(i32, TrialOutcome)> {
    values.iter().map(|&v| (v, TrialOutcome::Passed)).collect()
}

#[tokio::test]
async fn finds_threshold_with_margin() {
    let lab = Lab::new(-25).await;
    let h = lab.tune(Goal::CoolPerformance).await;

    let mut expected = passed(&[-5, -10, -15, -20, -25]);
    expected.push((-30, TrialOutcome::Mce));
    assert_eq!(crate::executor::outcomes(&lab.rig), expected);
    assert_eq!(lab.lkg().await, -25);
    assert_eq!(lab.promoted().await, [-5, -10, -15, -20, -25]);
    assert_eq!(lab.calls.count("mark_failed"), 1);
    assert_eq!(h.status.borrow().stage, Stage::Monitoring);
    h.close().await;
}

#[tokio::test]
async fn crash_then_restart_retreats() {
    let mut lab = Lab::new(-19).await;
    lab.bench.crash_when(C0.parse().unwrap(), -20);
    let mut h = lab.spawn();
    h.send(start(Goal::CoolPerformance)).await;
    let ended = tokio::time::timeout(Duration::from_secs(20), &mut h.task)
        .await
        .expect("the executor ends")
        .expect("the executor does not panic");
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    assert_eq!(lab.calls.count("apply_candidate"), 4);
    let consults_before = lab.rig.consults().len();

    // The machine starts again with the daemon, which finds the crash.
    let old = lab.hwd;
    lab.hwd = restart_sim_hwd(old, lab.rig.dir.path(), hardware(-19)).await;
    lab.bench.set_handle(lab.hwd.sim.clone());
    let mut h = lab.spawn();
    until_planned(&mut h).await;

    let reasons = &lab.rig.consults()[consults_before].reasons;
    assert!(reasons.contains(&ConsultReason::Crash), "{reasons:?}");
    let mut expected = passed(&[-5, -10, -15]);
    expected.push((-20, TrialOutcome::Crashed));
    assert_eq!(crate::executor::outcomes(&lab.rig), expected);
    assert_eq!(
        lab.calls.count("apply_candidate"),
        4,
        "-20 was applied again"
    );
    assert_eq!(lab.lkg().await, -15);
    h.close().await;
}

#[tokio::test]
async fn goal_change_keeps_history() {
    let lab = Lab::new(-25).await;
    let mut h = lab.tune(Goal::CoolPerformance).await;
    let measured = lab.bench.runs().len();
    assert_eq!(lab.rig.plans(), 1);

    h.send(start(Goal::CoolQuiet)).await;
    until(&mut h, |s| {
        s.goal == Some(Goal::CoolQuiet) && s.stage == Stage::Monitoring
    })
    .await;

    assert_eq!(lab.rig.plans(), 2);
    let history = lab.rig.context(1).history;
    let mut earlier: Vec<_> = history.iter().map(|t| (t.value, t.outcome)).collect();
    earlier.sort_by_key(|&(value, _)| -value);
    let mut expected = passed(&[-5, -10, -15, -20, -25]);
    expected.push((-30, TrialOutcome::Mce));
    assert_eq!(earlier, expected);
    assert!(history.iter().all(|t| t.goal == Goal::CoolPerformance));
    // Only the first plan was preceded by a measurement, and the second one
    // needed no run of its own.
    let runs = lab.bench.runs();
    assert_eq!(runs.len(), measured, "the new plan caused runs");
    let idle = |r: &&BenchRun| r.kind == PatternKind::Idle;
    assert_eq!(runs.iter().filter(idle).count(), 1, "measured again");
    h.close().await;
}
