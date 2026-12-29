//! Re-testing the kept curve-optimizer values after a power, boost or
//! temperature ceiling changed: when it starts, what it runs and how each
//! ending leaves the flag.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::{BoxFuture, ConsultReason, TrialOutcome};
use aituner_brain::{
    AwakeLock, BenchError, BenchRun, BrainConfig, Clock, Command, ExecConfig, ExecOutcome,
    HistoryStore, IdleGate, Interrupt, LoadCrash, ManualClock, Observation, Session,
    SocketHwdClient,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind, PlatformError};
use aituner_schema::{
    CoolingEmergency, EventKind, Goal, KnobChange, KnobId, PatternKind, RevertReason, Stage,
    TestMode, WaitReason,
};

use crate::boost::{SIM, boost_trial, clocked, keep_boost, set_highest_goal, settled, spawn_away};
use crate::executor::{
    Key, Parts, Rig, START_MS, cores, outcomes, until, until_planned, until_stopped, until_waiting,
};
use crate::monitor::mce;
use crate::support::{
    Cooling, CountingHwd, ExecHarness, FAN, FakeActivity, FakeAwake, ScriptedBench, SimHwd,
    SimHwdOptions, clean_observation, restart_sim_hwd,
};
use crate::trial::{consulting, goal_set, planned, with_trial};

const C0: &str = "cpu.co.core0";
const C1: &str = "cpu.co.core1";
const C3: &str = "cpu.co.core3";
const C5: &str = "cpu.co.core5";
const HOURS_3: u64 = 3 * 3_600_000;
const LIGHT: PatternKind = PatternKind::CpuSingleCoreLight;
const HEAVY: PatternKind = PatternKind::CpuAllCoreHeavy;

fn id(name: &str) -> KnobId {
    name.parse().unwrap()
}

/// Keeps `target` of `knob` in steps the daemon accepts.
async fn keep(hwd: &SimHwd, knob: &str, target: i32) {
    let mut core = hwd.hwd.lock().await;
    let mut at = 0;
    while at != target {
        at = (at - 5).max(target);
        let change = KnobChange {
            knob: id(knob),
            value: at,
        };
        core.apply_candidate(&[change], Instant::now()).unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
}

async fn lkg(hwd: &SimHwd, name: &str) -> i32 {
    let knobs = hwd.hwd.lock().await.knobs();
    knobs.iter().find(|k| k.spec.id == id(name)).unwrap().lkg
}

/// What a run of `kind` on `cpu` shows when it saw `errors` and `mismatches`.
fn seen(
    kind: PatternKind,
    cpu: Option<u32>,
    errors: Vec<KernelError>,
    mismatches: u64,
) -> Observation {
    let run = BenchRun {
        phase_id: "co_recheck".into(),
        kind,
        cpu,
        period_ms: None,
        duration: Duration::from_secs(600),
        sampling: Duration::from_secs(1),
        metrics: Vec::new(),
        load: true,
    };
    Observation {
        kernel_errors: errors,
        mismatches,
        ..clean_observation(&run)
    }
}

/// The kind and CPU of every run made so far.
fn shape(runs: &Mutex<Vec<BenchRun>>) -> Vec<(PatternKind, Option<u32>)> {
    runs.lock()
        .unwrap()
        .iter()
        .map(|r| (r.kind, r.cpu))
        .collect()
}

fn mce_after(cpu: u32, clock: &dyn Clock) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: clock.now_unix_ms() + 1,
        line: "mce".into(),
        cpu: Some(cpu),
    }
}

/// An error of `cpu` that was logged a second ago, as the run in progress
/// makes the clock tell.
fn mce_during_a_run(cpu: u32, clock: &ManualClock) -> KernelError {
    clock.advance(Duration::from_secs(1));
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: clock.now_unix_ms(),
        line: "mce".into(),
        cpu: Some(cpu),
    }
}

/// Run of all cores that computed wrongly on the logical CPUs `cpus`.
fn wrong_on(cpus: &[u32]) -> Observation {
    Observation {
        mismatches: cpus.len() as u64,
        mismatch_cpus: cpus.to_vec(),
        ..seen(HEAVY, None, Vec::new(), 0)
    }
}

/// An awake lock that never gives the computer a reason to stay awake.
pub(crate) struct BrokenAwake;

impl AwakeLock for BrokenAwake {
    fn acquire<'a>(&'a self, _why: &'a str) -> BoxFuture<'a, Result<Box<dyn Send>, PlatformError>> {
        Box::pin(async { Err(PlatformError::Io("no inhibitor".into())) })
    }
}

/// Makes the first `knobs` call of the daemon after the flag returned is set
/// fail, and no other.
fn fail_knobs_once_after(k: &Kept) -> Arc<AtomicBool> {
    let after = Arc::new(AtomicBool::new(false));
    let (ran, calls_since, calls) = (after.clone(), AtomicUsize::new(0), k.calls.clone());
    k.calls.on_call(
        "knobs",
        Box::new(move || {
            if !ran.load(Ordering::SeqCst) {
                return;
            }
            match calls_since.fetch_add(1, Ordering::SeqCst) {
                0 => calls.set_failing("knobs", true),
                1 => calls.set_failing("knobs", false),
                _ => {}
            }
        }),
    );
    after
}

/// A daemon that keeps the values asked for, and a session whose plan is done
/// and whose ceiling changed. The user is away.
struct Kept {
    rig: Rig,
    hwd: SimHwd,
    calls: Arc<CountingHwd>,
    user: Arc<FakeActivity>,
    awake: Arc<FakeAwake>,
    session: Session,
}

impl Kept {
    async fn new(values: &[(&str, i32)]) -> Self {
        Self::on(SimHwdOptions::default(), values).await
    }

    async fn on(options: SimHwdOptions, values: &[(&str, i32)]) -> Self {
        Self::with_model(consulting(Vec::new()), options, values).await
    }

    async fn with_model(
        model: aituner_ai::testing::FakeProvider,
        options: SimHwdOptions,
        values: &[(&str, i32)],
    ) -> Self {
        let (rig, hwd) = Rig::with_hardware(model, options).await;
        goal_set(&hwd).await;
        for &(knob, target) in values {
            keep(&hwd, knob, target).await;
        }
        let seq = hwd.hwd.lock().await.status().last_event_seq;
        let calls = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
            &hwd.socket,
        ))));
        let session = Session {
            phase_index: 1,
            stage: Stage::Monitoring,
            co_recheck: true,
            ..planned(seq, &[C0, C1, C3])
        };
        Self {
            rig,
            hwd,
            calls,
            user: Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
            awake: Arc::new(FakeAwake::default()),
            session,
        }
    }

    fn parts(&self, bench: ScriptedBench) -> Parts {
        self.parts_with(bench, self.awake.clone())
    }

    /// Parts whose computer is kept awake by `awake`.
    fn parts_with(&self, bench: ScriptedBench, awake: Arc<dyn AwakeLock>) -> Parts {
        Parts {
            hwd: self.calls.clone(),
            bench: Box::new(bench),
            gate: Some(IdleGate::new(self.user.clone(), awake)),
            ..self.rig.parts(&self.hwd)
        }
    }

    fn spawn_with(&self, parts: Parts) -> ExecHarness {
        self.rig.store().save_session(&self.session).unwrap();
        self.rig.spawn(parts)
    }

    fn spawn(&self, bench: ScriptedBench) -> ExecHarness {
        self.spawn_with(self.parts(bench))
    }

    /// The session of a brain whose test was cut short by a crash of the
    /// computer: the mark is set and `kept` is what was under test.
    fn crashed_during_recheck(&mut self, kept: &[(&str, i32)]) {
        self.session.co_recheck_running = true;
        self.session.co_recheck_boot = Some("boot-1".into());
        self.session.co_recheck_kept = kept
            .iter()
            .map(|&(knob, value)| KnobChange {
                knob: id(knob),
                value,
            })
            .collect();
    }

    /// Waits until the flag is gone.
    async fn until_cleared(&self, h: &mut ExecHarness) {
        until(h, |_| !self.rig.session().co_recheck).await;
    }

    /// Waits until three hours of simulated time passed.
    async fn until_hours_passed(&self, h: &mut ExecHarness) {
        until(h, |_| self.rig.clock.now_unix_ms() > START_MS + HOURS_3).await;
    }
}

#[tokio::test]
async fn ceiling_pass_sets_recheck() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = set_highest_goal(&hwd).await;
    rig.store()
        .save_session(&boost_trial(seq, SIM, 25))
        .unwrap();
    let mut h = spawn_away(&rig, &hwd, settled(&hwd), clocked(&[5_480.0]));
    until_planned(&mut h).await;

    assert_eq!(hwd.sim.value(&id(SIM)), 25);
    assert!(rig.session().co_recheck);
}

/// A ceiling raised and kept whose reply was lost is neither tested again
/// nor judged by the clock it reached, but it is not forgotten either.
#[tokio::test]
async fn a_kept_ceiling_whose_reply_was_lost_sets_recheck_and_the_plateau() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    set_highest_goal(&hwd).await;
    keep(&hwd, C3, -10).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    rig.store()
        .save_session(&boost_trial(seq, SIM, 25))
        .unwrap();
    let client = settled(&hwd);
    client.lose_next_reply("promote");
    let mut h = spawn_away(&rig, &hwd, client, clocked(&[5_480.0]));
    until(&mut h, |_| rig.session().co_recheck).await;

    // The daemon kept the raise.
    assert_eq!(hwd.sim.value(&id(SIM)), 25);
    assert!(rig.session().boost_plateau);
}

/// The raise that was judged by the clock it reached is not stopped for lack
/// of a judgement.
#[tokio::test]
async fn a_kept_ceiling_that_was_judged_does_not_set_the_plateau() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    set_highest_goal(&hwd).await;
    keep(&hwd, C3, -10).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    rig.store()
        .save_session(&boost_trial(seq, SIM, 25))
        .unwrap();
    let mut h = spawn_away(&rig, &hwd, settled(&hwd), clocked(&[5_480.0]));
    until(&mut h, |_| rig.session().co_recheck).await;
    // Let the brain read the daemon's event of the promote too.
    until(&mut h, |_| rig.session().last_event_seq != Some(seq)).await;

    assert_eq!(rig.session().boost_best_mhz, Some(5_480));
    assert!(!rig.session().boost_plateau);
}

/// A ceiling kept by hand puts the kept values to the test again as well.
#[tokio::test]
async fn a_ceiling_promoted_by_hand_sets_recheck() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    set_highest_goal(&hwd).await;
    keep(&hwd, C3, -10).await;
    // Long enough for the kept values to count as stable.
    hwd.hwd
        .lock()
        .await
        .tick(Instant::now() + Duration::from_secs(3_600));
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let session = Session {
        phase_index: 1,
        stage: Stage::Monitoring,
        ..planned(seq, &[C3])
    };
    rig.store().save_session(&session).unwrap();
    keep_boost(&hwd, 25).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    until(&mut h, |_| rig.session().co_recheck).await;
    assert_eq!(hwd.sim.value(&id(SIM)), 25);
}

#[tokio::test]
async fn a_passed_curve_optimizer_trial_does_not_set_recheck() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C1, -5)]))
        .unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    until_planned(&mut h).await;

    assert_eq!(hwd.sim.value(&id(C1)), -5);
    assert!(!rig.session().co_recheck);
}

#[tokio::test]
async fn snap_event_sets_recheck() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    set_highest_goal(&hwd).await;
    keep_boost(&hwd, 25).await;
    let seq = {
        let mut core = hwd.hwd.lock().await;
        let seq = core.status().last_event_seq;
        core.set_goal(Goal::CoolQuiet).unwrap();
        seq
    };
    let session = Session {
        phase_index: 1,
        stage: Stage::Monitoring,
        ..planned(seq, &[C1])
    };
    rig.store().save_session(&session).unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    until(&mut h, |_| rig.session().co_recheck).await;

    // The daemon put boost back to factory.
    assert_eq!(hwd.sim.value(&id(SIM)), 0);
}

#[tokio::test]
async fn recheck_runs_each_tuned_core_then_all_core() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(
        shape(&runs),
        [(LIGHT, Some(1)), (LIGHT, Some(3)), (HEAVY, None)]
    );
    assert!(
        runs.lock()
            .unwrap()
            .iter()
            .all(|r| r.duration == Duration::from_secs(600) && r.phase_id == "co_recheck")
    );
}

#[tokio::test]
async fn recheck_uses_verified_loads() {
    for mode in [TestMode::NormalUse, TestMode::IdleOnly] {
        let mut k = Kept::new(&[(C1, -5), (C3, -10)]).await;
        k.session.test_mode = mode;
        let bench = ScriptedBench::new(Vec::new());
        let runs = bench.runs();
        let mut h = k.spawn(bench);
        k.until_cleared(&mut h).await;

        let runs = runs.lock().unwrap();
        assert_eq!(runs.len(), 3, "{mode:?}");
        for run in runs.iter() {
            assert!(run.load, "{mode:?}: {run:?}");
            assert!(matches!(run.kind, LIGHT | HEAVY), "{mode:?}: {run:?}");
        }
    }
}

#[tokio::test]
async fn recheck_mce_steps_core_back_and_repeats() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(vec![
        Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
        Ok(seen(LIGHT, Some(3), vec![mce(3)], 0)),
    ]);
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    // The sweep began again from the first core, and the model was not asked.
    assert_eq!(
        shape(&runs),
        [
            (LIGHT, Some(1)),
            (LIGHT, Some(3)),
            (LIGHT, Some(1)),
            (LIGHT, Some(3)),
            (HEAVY, None)
        ]
    );
    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(lkg(&k.hwd, C1).await, -5);
    assert_eq!(
        outcomes(&k.rig),
        [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)]
    );
    assert!(k.rig.consults().is_empty());
    assert!(k.rig.session().pending_reasons.is_empty());
}

#[tokio::test]
async fn recheck_mismatch_on_single_core_steps_that_core_back() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(vec![
        Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
        Ok(seen(LIGHT, Some(3), Vec::new(), 2)),
    ]);
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(runs.lock().unwrap().len(), 5);
    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(lkg(&k.hwd, C1).await, -5);
    assert_eq!(
        outcomes(&k.rig),
        [
            (-10, TrialOutcome::ComputeMismatch),
            (-9, TrialOutcome::SteppedBack)
        ]
    );
    assert!(k.rig.consults().is_empty());
}

/// A load that crashed in the re-test, on `cpu` if one is known.
fn crashed_on(cpu: Option<u32>, of: Observation) -> Observation {
    Observation {
        load_crash: Some(LoadCrash { cpu }),
        ..of
    }
}

#[tokio::test]
async fn a_crash_of_the_load_steps_back_the_core_it_was_on() {
    // The load of one core, one of all cores that names a CPU, and one that
    // crashed as the user came back.
    let returned = Observation {
        interrupted: Some(Interrupt::UserReturned),
        ..seen(LIGHT, Some(3), Vec::new(), 0)
    };
    let clean = |cpu| Ok(seen(LIGHT, Some(cpu), Vec::new(), 0));
    let all = seen(HEAVY, None, Vec::new(), 0);
    for results in [
        vec![
            clean(1),
            Ok(crashed_on(Some(3), seen(LIGHT, Some(3), Vec::new(), 0))),
        ],
        vec![clean(1), clean(3), Ok(crashed_on(Some(3), all.clone()))],
        vec![clean(1), Ok(crashed_on(Some(3), returned))],
        // The load of core 1 was not there yet, and crashed on core 3.
        vec![Ok(crashed_on(Some(3), seen(LIGHT, Some(1), Vec::new(), 0)))],
        // The log names a core where the crash does not.
        vec![
            clean(1),
            clean(3),
            Ok(crashed_on(None, seen(HEAVY, None, vec![mce(3)], 0))),
        ],
    ] {
        let by_the_log = matches!(results.last(), Some(Ok(o)) if !o.kernel_errors.is_empty());
        let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
        let mut h = k.spawn(ScriptedBench::new(results));
        k.until_cleared(&mut h).await;

        assert_eq!(lkg(&k.hwd, C3).await, -9);
        assert_eq!(lkg(&k.hwd, C1).await, -5);
        let failed = match by_the_log {
            true => TrialOutcome::Mce,
            false => TrialOutcome::LoadCrashed,
        };
        assert_eq!(
            outcomes(&k.rig),
            [(-10, failed), (-9, TrialOutcome::SteppedBack)]
        );
        assert!(k.rig.consults().is_empty());
    }
}

/// The runs of a re-test of cores 1 and 3 whose last one, of all cores, shows
/// something.
fn at_last(last: Observation) -> ScriptedBench {
    ScriptedBench::new(vec![
        Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
        Ok(seen(LIGHT, Some(3), Vec::new(), 0)),
        Ok(last),
    ])
}

/// Nothing but the kept values is on test, so each of them may be the cause:
/// as after a crash of the computer in the re-test, all are stepped back once
/// and it is not repeated.
#[tokio::test]
async fn an_error_of_the_load_on_no_known_core_steps_each_kept_one_back_and_is_told() {
    let all = seen(HEAVY, None, Vec::new(), 0);
    let wrong = |cpus: Vec<u32>| Observation {
        mismatches: 2,
        mismatch_cpus: cpus,
        ..all.clone()
    };
    let returned = Observation {
        interrupted: Some(Interrupt::UserReturned),
        ..all.clone()
    };
    let nameless = KernelError {
        cpu: None,
        ..mce(1)
    };
    for (last, failed) in [
        (crashed_on(None, all.clone()), TrialOutcome::LoadCrashed),
        (crashed_on(None, returned), TrialOutcome::LoadCrashed),
        (wrong(Vec::new()), TrialOutcome::ComputeMismatch),
        // A CPU that belongs to no core.
        (wrong(vec![4000]), TrialOutcome::ComputeMismatch),
        // A log that names none either.
        (
            crashed_on(None, seen(HEAVY, None, vec![nameless], 0)),
            TrialOutcome::LoadCrashed,
        ),
    ] {
        let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
        let bench = at_last(last);
        let runs = bench.runs();
        let mut h = k.spawn(bench);
        until(&mut h, |_| !k.rig.consults().is_empty()).await;
        until(&mut h, |s| s.stage == Stage::Monitoring).await;

        assert_eq!((lkg(&k.hwd, C1).await, lkg(&k.hwd, C3).await), (-4, -9));
        assert_eq!(
            trial_records(&k.rig),
            [
                (C1.into(), -5, failed),
                (C3.into(), -10, failed),
                (C1.into(), -4, TrialOutcome::SteppedBack),
                (C3.into(), -9, TrialOutcome::SteppedBack),
            ]
        );
        let told = &k.rig.consults()[0];
        assert!(told.reasons.contains(&ConsultReason::ErrorEvent));
        k.until_hours_passed(&mut h).await;
        assert_eq!(runs.lock().unwrap().len(), 3);
        assert!(!k.rig.session().co_recheck);
    }
}

/// It is named, but its core has no kept value to blame: the others were on
/// too, and it is as if none were known.
#[tokio::test]
async fn an_error_of_the_load_on_a_core_at_factory_steps_each_kept_one_back() {
    let all = |errors| seen(HEAVY, None, errors, 0);
    let one = seen(LIGHT, Some(1), Vec::new(), 0);
    let clean = |cpu| Ok(seen(LIGHT, Some(cpu), Vec::new(), 0));
    let after_both = |last| vec![clean(1), clean(3), Ok(last)];
    let (crashed, wrong) = (TrialOutcome::LoadCrashed, TrialOutcome::ComputeMismatch);
    for (case, results, failed) in [
        (
            "the crash names it",
            after_both(crashed_on(Some(5), all(Vec::new()))),
            crashed,
        ),
        (
            "the load of one core crashed on it",
            vec![Ok(crashed_on(Some(5), one))],
            crashed,
        ),
        ("its result was wrong", after_both(wrong_on(&[5])), wrong),
        (
            "the log names it beside a crash",
            after_both(crashed_on(None, all(vec![mce(5)]))),
            crashed,
        ),
    ] {
        let made = results.len();
        let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
        let bench = ScriptedBench::new(results);
        let runs = bench.runs();
        let mut h = k.spawn(bench);
        until(&mut h, |_| !k.rig.consults().is_empty()).await;
        k.until_hours_passed(&mut h).await;

        assert_eq!(
            trial_records(&k.rig),
            [
                (C1.into(), -5, failed),
                (C3.into(), -10, failed),
                (C1.into(), -4, TrialOutcome::SteppedBack),
                (C3.into(), -9, TrialOutcome::SteppedBack),
            ],
            "{case}"
        );
        assert_eq!(runs.lock().unwrap().len(), made, "{case}");
        assert!(!k.rig.session().co_recheck, "{case}");
    }
}

/// Of several cores that are named, the kept ones are to blame.
#[tokio::test]
async fn an_error_on_a_kept_core_and_one_at_factory_steps_the_kept_one_back() {
    let all = |errors| seen(HEAVY, None, errors, 0);
    for last in [
        wrong_on(&[3, 5]),
        crashed_on(Some(5), wrong_on(&[3])),
        crashed_on(Some(3), all(vec![mce(5)])),
        crashed_on(Some(5), all(vec![mce(3)])),
    ] {
        let case = format!("{last:?}");
        let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
        let mut h = k.spawn(at_last(last));
        k.until_cleared(&mut h).await;
        assert_eq!(
            (lkg(&k.hwd, C1).await, lkg(&k.hwd, C3).await),
            (-5, -9),
            "{case}"
        );
        assert!(k.rig.consults().is_empty(), "{case}");
    }
}

/// Exactly once, wherever the brain ends: before a step was taken, or after
/// the daemon took one that the brain did not hear of.
#[tokio::test]
async fn the_steps_back_of_every_core_survive_a_restart_of_the_brain() {
    for one_taken in [false, true] {
        let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
        k.calls.set_failing("reserve_candidate", true);
        k.rig.store().save_session(&k.session).unwrap();
        keep_saved_sessions(&k.rig);
        let bench = at_last(crashed_on(None, seen(HEAVY, None, Vec::new(), 0)));
        let mut h = k.rig.spawn(k.parts(bench));
        until(&mut h, |_| {
            k.rig.session().owed_step_backs.len() == 2 && !k.rig.session().co_recheck_running
        })
        .await;
        h.close().await;
        assert_eq!((lkg(&k.hwd, C1).await, lkg(&k.hwd, C3).await), (-5, -10));
        // There is no moment at which only one half is stored.
        for (saved, records) in saved_sessions(&k.rig) {
            let owed = saved.owed_step_backs.len();
            assert_eq!(saved.co_recheck, owed == 0, "{saved:?}");
            assert_eq!(records, owed as i64);
        }

        if one_taken {
            let mut core = k.hwd.hwd.lock().await;
            let change = KnobChange {
                knob: id(C3),
                value: -9,
            };
            core.apply_candidate(&[change], Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }
        k.calls.set_failing("reserve_candidate", false);
        let mut h = k.rig.spawn(k.parts(ScriptedBench::new(Vec::new())));
        until(&mut h, |_| k.rig.session().owed_step_backs.is_empty()).await;
        k.until_hours_passed(&mut h).await;

        assert_eq!((lkg(&k.hwd, C1).await, lkg(&k.hwd, C3).await), (-4, -9));
        let failed = trial_records(&k.rig);
        let failed = failed.iter().filter(|r| r.2 == TrialOutcome::LoadCrashed);
        assert_eq!(failed.count(), 2);
    }
}

#[tokio::test]
async fn a_machine_check_and_a_mismatch_of_one_core_give_one_step_back() {
    let k = Kept::new(&[(C3, -10)]).await;
    let bench = ScriptedBench::new(vec![Ok(seen(LIGHT, Some(3), vec![mce(3)], 2))]);
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(k.calls.count("apply_candidate"), 1);
    assert_eq!(
        outcomes(&k.rig),
        [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)]
    );
}

/// One event gives one step back, from the value that was tested, whatever
/// the daemon does meanwhile.
#[tokio::test]
async fn an_error_is_blamed_once_when_the_daemon_fails_once() {
    for mismatches in [0, 2] {
        let k = Kept::new(&[(C3, -10)]).await;
        let mut bench =
            ScriptedBench::new(vec![Ok(seen(LIGHT, Some(3), vec![mce(3)], mismatches))]);
        let (log, clock) = (bench.log(), k.rig.clock.clone());
        let ran = fail_knobs_once_after(&k);
        let once = AtomicBool::new(false);
        bench.on_run(Box::new(move |_| {
            if !once.swap(true, Ordering::SeqCst) {
                // What the bench read from the log of the same run.
                log.lock().unwrap().push(mce_during_a_run(3, &clock));
                ran.store(true, Ordering::SeqCst);
            }
        }));
        let mut h = k.spawn(bench);
        k.until_cleared(&mut h).await;

        assert_eq!(lkg(&k.hwd, C3).await, -9, "{mismatches}");
        assert_eq!(
            outcomes(&k.rig),
            [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)],
            "{mismatches}"
        );
        assert!(k.rig.consults().is_empty(), "{mismatches}");
    }
}

#[tokio::test]
async fn a_mismatch_survives_a_daemon_that_fails_once() {
    let k = Kept::new(&[(C3, -10)]).await;
    let mut bench = ScriptedBench::new(vec![Ok(seen(LIGHT, Some(3), Vec::new(), 2))]);
    let ran = fail_knobs_once_after(&k);
    bench.on_run(Box::new(move |_| ran.store(true, Ordering::SeqCst)));
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(
        outcomes(&k.rig),
        [
            (-10, TrialOutcome::ComputeMismatch),
            (-9, TrialOutcome::SteppedBack)
        ]
    );
}

/// A line logged between two runs is not skipped by the mark that follows
/// the error of a later run.
#[tokio::test]
async fn an_error_between_two_runs_is_not_lost_when_a_later_run_has_one() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let later = KernelError {
        at_unix_ms: START_MS + 5_000,
        ..mce(3)
    };
    let mut bench = ScriptedBench::new(vec![
        Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
        Ok(seen(LIGHT, Some(3), vec![later], 0)),
    ]);
    let (log, clock, once) = (bench.log(), k.rig.clock.clone(), AtomicBool::new(false));
    bench.on_run(Box::new(move |run| {
        if run.cpu == Some(3) && !once.swap(true, Ordering::SeqCst) {
            // Logged after the first run was over, and not seen by the second.
            log.lock().unwrap().push(mce_during_a_run(1, &clock));
        }
    }));
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!((lkg(&k.hwd, C1).await, lkg(&k.hwd, C3).await), (-4, -9));
    assert!(k.rig.consults().is_empty());
}

#[tokio::test]
async fn recheck_clean_clears_flag() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let mut h = k.spawn(ScriptedBench::new(Vec::new()));
    k.until_cleared(&mut h).await;
    h.close().await;

    let session = k.rig.session();
    assert!(!session.co_recheck && !session.co_recheck_running);
    assert!(session.pending_reasons.is_empty());
    assert!(k.rig.consults().is_empty());
    assert!(outcomes(&k.rig).is_empty());
    assert_eq!(k.calls.count("apply_candidate"), 0);
}

#[tokio::test]
async fn recheck_user_return_keeps_flag() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let (user, once) = (k.user.clone(), AtomicBool::new(false));
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            user.set(Activity::Active);
        }
    }));
    let mut h = k.spawn(bench);
    until(&mut h, |_| !runs.lock().unwrap().is_empty()).await;
    until_waiting(&mut h, WaitReason::NotIdle).await;

    let session = k.rig.session();
    assert!(session.co_recheck && !session.co_recheck_running);
    assert_eq!(shape(&runs), [(LIGHT, Some(1))]);
    assert!(outcomes(&k.rig).is_empty());
    assert!(k.rig.consults().is_empty());

    // The sweep is made again once the user is away.
    k.user.set(Activity::Idle { since_unix_ms: 2 });
    k.until_cleared(&mut h).await;
    assert_eq!(runs.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn normal_use_recheck_waits_for_idle() {
    let k = Kept::new(&[(C1, -5)]).await;
    assert_eq!(k.session.test_mode, TestMode::NormalUse);
    k.user.set(Activity::Active);
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    until_waiting(&mut h, WaitReason::NotIdle).await;
    k.until_hours_passed(&mut h).await;

    assert!(runs.lock().unwrap().is_empty());
    assert!(k.rig.session().co_recheck);

    k.user.set(Activity::Idle { since_unix_ms: 2 });
    k.until_cleared(&mut h).await;
    assert_eq!(shape(&runs), [(LIGHT, Some(1)), (HEAVY, None)]);
}

#[tokio::test]
async fn waiting_for_idle_still_notices_errors() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    k.user.set(Activity::Active);
    let bench = ScriptedBench::new(Vec::new());
    let (log, runs) = (bench.log(), bench.runs());
    let mut h = k.spawn(bench);
    until_waiting(&mut h, WaitReason::NotIdle).await;
    k.until_hours_passed(&mut h).await;

    log.lock().unwrap().push(mce_after(3, k.rig.clock.as_ref()));
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Monitoring]);
    assert!(runs.lock().unwrap().is_empty());
    assert!(k.rig.session().co_recheck);
}

#[tokio::test]
async fn waiting_for_idle_does_not_stop_the_scheduled_consultation() {
    let mut k = Kept::new(&[(C1, -5)]).await;
    k.user.set(Activity::Active);
    // The model asked to be consulted in two hours.
    k.session.next_consult_minutes = Some(120);
    let mut h = k.spawn(ScriptedBench::new(Vec::new()));
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Scheduled]);
}

#[tokio::test]
async fn no_gate_keeps_the_flag_and_goes_on_monitoring() {
    let k = Kept::new(&[(C3, -10)]).await;
    let bench = ScriptedBench::new(Vec::new());
    let (log, runs) = (bench.log(), bench.runs());
    let mut h = k.spawn_with(Parts {
        gate: None,
        ..k.parts(bench)
    });
    k.until_hours_passed(&mut h).await;
    assert!(runs.lock().unwrap().is_empty());
    assert!(k.rig.session().co_recheck);

    // Monitoring is not blocked by the flag.
    log.lock().unwrap().push(mce_after(3, k.rig.clock.as_ref()));
    until(&mut h, |_| outcomes(&k.rig).len() == 2).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert!(runs.lock().unwrap().is_empty());
    assert!(k.rig.session().co_recheck);
}

/// The test of the kept values needs no model, so a provider that refuses
/// does not hold it back, even with a consultation waiting to be made.
#[tokio::test]
async fn the_recheck_goes_on_while_the_model_is_refused() {
    let refused = (0..500).map(|_| Err(aituner_ai::AiError::Auth)).collect();
    let mut k = Kept::with_model(consulting(refused), SimHwdOptions::default(), &[(C3, -10)]).await;
    k.session.pending_reasons = vec![ConsultReason::TrialPassed];
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(shape(&runs), [(LIGHT, Some(3)), (HEAVY, None)]);
    // The save that clears the flag comes before the step that says why the
    // model is not asked.
    until(&mut h, |_| {
        k.rig.session().waiting == Some(WaitReason::ProviderRefused)
    })
    .await;
    // The consultation it did not make is still to be made.
    assert!(
        k.rig
            .session()
            .pending_reasons
            .contains(&ConsultReason::TrialPassed)
    );
}

#[tokio::test]
async fn recheck_does_not_start_while_a_candidate_is_on_the_hardware() {
    let k = Kept::new(&[(C3, -10)]).await;
    let manual = KnobChange {
        knob: id(C0),
        value: -5,
    };
    k.hwd
        .hwd
        .lock()
        .await
        .apply_candidate(&[manual], Instant::now())
        .unwrap();
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    k.until_hours_passed(&mut h).await;

    // Not even the computer is kept awake for it.
    assert!(runs.lock().unwrap().is_empty());
    assert_eq!(k.awake.taken(), 0);
    assert!(k.rig.session().co_recheck);

    k.hwd
        .hwd
        .lock()
        .await
        .revert_to_lkg(RevertReason::Requested)
        .unwrap();
    k.until_cleared(&mut h).await;
    assert_eq!(shape(&runs), [(LIGHT, Some(3)), (HEAVY, None)]);
}

#[tokio::test]
async fn a_candidate_that_appears_between_runs_ends_the_sweep_without_a_verdict() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let core = k.hwd.hwd.clone();
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            let manual = KnobChange {
                knob: id(C0),
                value: -5,
            };
            let mut core = core.try_lock().expect("the daemon is free");
            core.apply_candidate(&[manual], Instant::now()).unwrap();
        }
    }));
    let mut h = k.spawn(bench);
    k.until_hours_passed(&mut h).await;

    assert_eq!(shape(&runs), [(LIGHT, Some(1))]);
    let session = k.rig.session();
    assert!(session.co_recheck && !session.co_recheck_running);
    assert!(session.pending_reasons.is_empty());
}

#[tokio::test]
async fn a_kept_value_that_changes_between_runs_ends_the_sweep_and_begins_it_again() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let core = k.hwd.hwd.clone();
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            // Somebody keeps another value for the core after it was tested.
            let by_hand = KnobChange {
                knob: id(C3),
                value: -9,
            };
            let mut core = core.try_lock().expect("the daemon is free");
            core.apply_candidate(&[by_hand], Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }
    }));
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    // What the first run tested is not what is kept any more: the sweep that
    // follows is the one that counts.
    assert_eq!(
        shape(&runs),
        [
            (LIGHT, Some(1)),
            (LIGHT, Some(1)),
            (LIGHT, Some(3)),
            (HEAVY, None)
        ]
    );
    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert!(k.rig.session().pending_reasons.is_empty());
}

/// Errors the kernel logged while no run of the sweep was under way are
/// blamed like those of a run: the step back is owed and the sweep is made
/// again, without a consultation of the model.
#[tokio::test]
async fn an_error_logged_after_the_last_run_steps_back_and_repeats() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let (log, runs) = (bench.log(), bench.runs());
    let (clock, once) = (k.rig.clock.clone(), AtomicBool::new(false));
    bench.on_run(Box::new(move |run| {
        if run.kind == HEAVY && !once.swap(true, Ordering::SeqCst) {
            log.lock().unwrap().push(mce_during_a_run(3, &clock));
        }
    }));
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(runs.lock().unwrap().len(), 6);
    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(
        outcomes(&k.rig),
        [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)]
    );
    assert!(k.rig.consults().is_empty());
    assert!(k.rig.session().pending_reasons.is_empty());
}

/// An error that no kept value can be blamed for ends the matter here too.
#[tokio::test]
async fn an_error_logged_after_the_last_run_of_no_tuned_core_is_not_repeated() {
    let k = Kept::new(&[(C1, -5)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let (log, runs) = (bench.log(), bench.runs());
    let (clock, once) = (k.rig.clock.clone(), AtomicBool::new(false));
    bench.on_run(Box::new(move |run| {
        if run.kind == HEAVY && !once.swap(true, Ordering::SeqCst) {
            // Core 0 is at factory.
            log.lock().unwrap().push(mce_during_a_run(0, &clock));
        }
    }));
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(runs.lock().unwrap().len(), 2);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    assert!(!k.rig.session().co_recheck);
    assert_eq!(lkg(&k.hwd, C1).await, -5);
}

/// A core with no known logical CPU cannot be tested, so the sweep over the
/// others does not end clean.
#[tokio::test]
async fn a_core_without_a_known_cpu_does_not_end_the_sweep_clean() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = k.spawn_with(Parts {
        // Cores 0 and 1 only.
        cores: cores()[..2].to_vec(),
        ..k.parts(bench)
    });
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(shape(&runs), [(LIGHT, Some(1)), (HEAVY, None)]);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    let session = k.rig.session();
    assert!(!session.co_recheck && !session.co_recheck_running);
}

/// A load that computed wrongly in the all-core run names the CPUs. Each
/// tuned core among them is owed a step back, the second thread of a core
/// counting as the core.
#[tokio::test]
async fn an_all_core_mismatch_on_a_tuned_core_steps_it_back_and_repeats() {
    for cpu in [3, 11] {
        let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
        let bench = ScriptedBench::new(vec![
            Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
            Ok(seen(LIGHT, Some(3), Vec::new(), 0)),
            Ok(wrong_on(&[cpu])),
        ]);
        let runs = bench.runs();
        let mut h = k.spawn(bench);
        k.until_cleared(&mut h).await;

        assert_eq!(runs.lock().unwrap().len(), 6, "cpu {cpu}");
        assert_eq!((lkg(&k.hwd, C1).await, lkg(&k.hwd, C3).await), (-5, -9));
        assert_eq!(
            outcomes(&k.rig),
            [
                (-10, TrialOutcome::ComputeMismatch),
                (-9, TrialOutcome::SteppedBack)
            ],
            "cpu {cpu}"
        );
        assert!(k.rig.consults().is_empty(), "cpu {cpu}");
    }
}

#[tokio::test]
async fn an_all_core_mismatch_on_several_cores_steps_each_back() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(vec![
        Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
        Ok(seen(LIGHT, Some(3), Vec::new(), 0)),
        Ok(wrong_on(&[11, 1, 9])),
    ]);
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!((lkg(&k.hwd, C1).await, lkg(&k.hwd, C3).await), (-4, -9));
    assert_eq!(
        outcomes(&k.rig),
        [
            (-5, TrialOutcome::ComputeMismatch),
            (-10, TrialOutcome::ComputeMismatch),
            (-4, TrialOutcome::SteppedBack),
            (-9, TrialOutcome::SteppedBack)
        ]
    );
    assert!(k.rig.consults().is_empty());
}

/// Core 0 is at factory: the kept value of core 1 steps back instead, and
/// repeating would never end.
#[tokio::test]
async fn an_all_core_mismatch_on_a_factory_core_ends_with_an_error_event() {
    let k = Kept::new(&[(C1, -5)]).await;
    let bench = ScriptedBench::new(vec![
        Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
        Ok(wrong_on(&[0, 8])),
    ]);
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    assert!(!k.rig.session().co_recheck);
    assert_eq!(lkg(&k.hwd, C1).await, -4);
    assert_eq!(
        outcomes(&k.rig),
        [
            (-5, TrialOutcome::ComputeMismatch),
            (-4, TrialOutcome::SteppedBack)
        ]
    );
}

/// The computer cannot be kept awake: the wait for the user is a round of
/// monitoring all the same.
#[tokio::test]
async fn a_computer_that_cannot_be_kept_awake_still_steps_back() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(Vec::new());
    let (log, runs) = (bench.log(), bench.runs());
    log.lock().unwrap().push(mce(3));
    let mut h = k.spawn_with(k.parts_with(bench, Arc::new(BrokenAwake)));
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Monitoring]);
    assert!(runs.lock().unwrap().is_empty());
    assert!(k.rig.session().co_recheck);
}

#[tokio::test]
async fn a_computer_that_cannot_be_kept_awake_still_gets_its_scheduled_consultation() {
    let mut k = Kept::new(&[(C1, -5)]).await;
    k.session.next_consult_minutes = Some(120);
    let mut h = k.spawn_with(k.parts_with(ScriptedBench::new(Vec::new()), Arc::new(BrokenAwake)));
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Scheduled]);
}

/// A log that cannot be read keeps the sweep from starting, and the
/// consultation the model asked for comes all the same.
#[tokio::test]
async fn a_log_that_cannot_be_read_does_not_keep_the_scheduled_consultation() {
    let mut k = Kept::new(&[(C1, -5)]).await;
    k.session.next_consult_minutes = Some(30);
    let mut bench = ScriptedBench::new(Vec::new());
    for _ in 0..400 {
        let broken = PlatformError::Io("no journal".into());
        bench.push_errors_since(Err(BenchError::KernelLog(broken)));
    }
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Scheduled]);
    assert!(k.rig.clock.now_unix_ms() < START_MS + 3_600_000);
}

fn failing_runs(count: usize) -> Vec<Result<Observation, BenchError>> {
    (0..count).map(|_| Err(BenchError::NeedsPeriod)).collect()
}

/// A run that never works must not load the computer for ever.
#[tokio::test]
async fn a_run_that_always_fails_is_given_up_after_three_sweeps() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(failing_runs(20));
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(runs.lock().unwrap().len(), 3);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    let session = k.rig.session();
    assert!(!session.co_recheck && !session.co_recheck_running);
}

#[tokio::test]
async fn a_run_that_fails_once_does_not_end_the_recheck() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let bench = ScriptedBench::new(failing_runs(1));
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(runs.lock().unwrap().len(), 4);
    assert!(k.rig.consults().is_empty());
}

/// Only sweeps cut one after the other count: a sweep that ends otherwise
/// starts the count again.
#[tokio::test]
async fn a_sweep_that_ends_otherwise_starts_the_count_of_failed_sweeps_again() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let mut script = failing_runs(1);
    script.push(Ok(seen(LIGHT, Some(1), Vec::new(), 0)));
    script.push(Ok(seen(LIGHT, Some(3), vec![mce(3)], 0)));
    script.extend(failing_runs(2));
    let bench = ScriptedBench::new(script);
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    // Three failed sweeps in all, but never three in a row.
    assert_eq!(runs.lock().unwrap().len(), 8);
    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert!(k.rig.consults().is_empty());
}

/// A reason the daemon's events add ends the sweep, whether or not the event
/// is one that the model must be consulted about by kind.
#[tokio::test]
async fn an_unreadable_sensor_restore_ends_the_sweep_and_clears_the_flag() {
    let cooling = Cooling::default();
    let options = SimHwdOptions {
        cooling: Some(cooling.clone()),
        ..SimHwdOptions::default()
    };
    let k = Kept::on(options, &[(C1, -5), (C3, -10)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let core = k.hwd.hwd.clone();
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            let slow = KnobChange {
                knob: id(FAN),
                value: 120,
            };
            let mut core = core.try_lock().expect("the daemon is free");
            core.apply_candidate(&[slow], Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
            cooling.set_readable(false);
            for _ in 0..3 {
                core.tick(Instant::now());
            }
            cooling.set_readable(true);
        }
    }));
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(runs.lock().unwrap().len(), 1);
    let consult = &k.rig.consults()[0];
    assert!(consult.reasons.contains(&ConsultReason::ErrorEvent));
    assert!(consult.events.iter().any(|e| matches!(
        e,
        aituner_ai::EventBrief::CoolingRestored {
            emergency: CoolingEmergency::TemperatureUnreadable,
            ..
        }
    )));
    assert!(!k.rig.session().co_recheck);
}

#[tokio::test]
async fn a_mismatch_in_the_all_core_run_clears_the_flag_with_an_error_event() {
    let k = Kept::new(&[(C1, -5)]).await;
    let bench = ScriptedBench::new(vec![
        Ok(seen(LIGHT, Some(1), Vec::new(), 0)),
        Ok(seen(HEAVY, None, Vec::new(), 1)),
    ]);
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(runs.lock().unwrap().len(), 2);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    assert!(!k.rig.session().co_recheck);
    // Of no known core: what was kept takes a step back.
    assert_eq!(lkg(&k.hwd, C1).await, -4);
    assert_eq!(
        outcomes(&k.rig),
        [
            (-5, TrialOutcome::ComputeMismatch),
            (-4, TrialOutcome::SteppedBack)
        ]
    );
}

/// An error that no kept value can be blamed for ends the matter: repeating
/// the sweep would never end.
#[tokio::test]
async fn an_error_of_no_tuned_core_does_not_repeat_the_sweep() {
    let no_cpu = KernelError {
        cpu: None,
        ..mce(0)
    };
    // Core 0 is at factory, so there is nothing to step back.
    for error in [mce(0), no_cpu] {
        let k = Kept::new(&[(C1, -5)]).await;
        let bench = ScriptedBench::new(vec![Ok(seen(LIGHT, Some(1), vec![error], 0))]);
        let runs = bench.runs();
        let mut h = k.spawn(bench);
        until(&mut h, |_| !k.rig.consults().is_empty()).await;

        assert_eq!(runs.lock().unwrap().len(), 1);
        assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
        assert!(!k.rig.session().co_recheck);
        assert_eq!(lkg(&k.hwd, C1).await, -5);
        assert_eq!(k.calls.count("apply_candidate"), 0);
    }
}

#[tokio::test]
async fn a_thermal_trip_ends_the_sweep_and_clears_the_flag() {
    let k = Kept::new(&[(C1, -5), (C3, -10)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let (sim, core) = (k.hwd.sim.clone(), k.hwd.hwd.clone());
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            let manual = KnobChange {
                knob: id(C0),
                value: -5,
            };
            let mut core = core.try_lock().expect("the daemon is free");
            // The daemon watches the temperature while a candidate is on.
            core.apply_candidate(&[manual], Instant::now()).unwrap();
            sim.set_metric("cpu.temp_c", 99.0);
            core.tick(Instant::now());
            sim.set_metric("cpu.temp_c", 50.0);
        }
    }));
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(runs.lock().unwrap().len(), 1);
    assert!(
        k.rig.consults()[0]
            .reasons
            .contains(&ConsultReason::Thermal)
    );
    let session = k.rig.session();
    assert!(!session.co_recheck && !session.co_recheck_running);
}

#[tokio::test]
async fn the_running_flag_is_saved_before_the_first_load_and_kept_after_a_crash() {
    let k = Kept::new(&[(C1, -5)]).await;
    let crashed = Observation {
        interrupted: Some(Interrupt::Crashed),
        ..seen(LIGHT, Some(1), Vec::new(), 0)
    };
    let mut bench = ScriptedBench::new(vec![Ok(crashed)]);
    let (stored, db) = (Arc::new(Mutex::new(None)), k.rig.db());
    let at_first_load = stored.clone();
    bench.on_run(Box::new(move |_| {
        let session = HistoryStore::open(&db).unwrap().load_session().unwrap();
        *at_first_load.lock().unwrap() = session.map(|s| s.co_recheck_running);
    }));
    let h = k.spawn(bench);
    // The channel stays open: only the crash may end the executor.
    let ExecHarness { commands, task, .. } = h;
    let outcome = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap();
    drop(commands);

    assert_eq!(outcome, ExecOutcome::MachineCrashed);
    assert_eq!(*stored.lock().unwrap(), Some(true));
    let session = k.rig.session();
    assert!(session.co_recheck && session.co_recheck_running);
    assert_eq!(k.calls.count("apply_candidate"), 0);
}

#[tokio::test]
async fn a_stale_running_flag_is_cleared_without_a_crash() {
    let mut k = Kept::new(&[(C1, -5)]).await;
    k.session.co_recheck_running = true;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    // No gate: the flag stays and the sweep does not start.
    let mut h = k.spawn_with(Parts {
        gate: None,
        ..k.parts(bench)
    });
    until(&mut h, |_| !k.rig.session().co_recheck_running).await;

    assert!(k.rig.session().co_recheck);
    assert!(runs.lock().unwrap().is_empty());
}

#[test]
fn session_without_recheck_fields_loads() {
    let session = Session::new(Goal::CoolQuiet, TestMode::NormalUse);
    let mut json = serde_json::to_value(&session).unwrap();
    let fields = json.as_object_mut().unwrap();
    for name in ["co_recheck", "co_recheck_running"] {
        assert!(fields.remove(name).is_some(), "{name}");
    }
    let loaded: Session = serde_json::from_value(json).unwrap();
    assert_eq!(loaded, session);
    assert!(!loaded.co_recheck && !loaded.co_recheck_running);
}

#[test]
fn the_recheck_length_follows_the_brain_config() {
    let config = BrainConfig {
        co_recheck_minutes: 7,
        ..BrainConfig::default()
    };
    assert_eq!(
        ExecConfig::from(&config).co_recheck,
        Duration::from_secs(420)
    );
}

async fn crash_reboot(mut k: Kept) -> Kept {
    k.hwd = restart_sim_hwd(k.hwd, k.rig.dir.path(), SimHwdOptions::default()).await;
    k.calls = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &k.hwd.socket,
    ))));
    k
}

fn trial_records(rig: &Rig) -> Vec<(String, i32, TrialOutcome)> {
    rig.store()
        .trials()
        .unwrap()
        .into_iter()
        .map(|t| (t.knob.to_string(), t.value, t.outcome))
        .collect()
}

/// A ceiling that the daemon put back to factory because its saved value was
/// out of range asks for a new test of the kept values, as a snapped one does.
#[tokio::test]
async fn a_ceiling_found_out_of_range_sets_recheck() {
    let k = Kept::new(&[(C3, -10)]).await;
    // Under another goal the daemon would lower the value as a raised one.
    set_highest_goal(&k.hwd).await;
    // Saved by an earlier run: a boost value that is no longer within range.
    let path = k.rig.dir.path().join("state/lkg.json");
    let mut saved: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    saved.insert(SIM.into(), 9_999.into());
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    let mut k = crash_reboot(k).await;
    k.session.co_recheck = false;
    let bench = ScriptedBench::new(Vec::new());
    // No gate: the test itself does not start and clear the flag again.
    let mut h = k.spawn_with(Parts {
        gate: None,
        ..k.parts(bench)
    });
    until(&mut h, |_| k.rig.session().co_recheck).await;
    assert_eq!(k.hwd.sim.value(&id(SIM)), 0);
}

#[tokio::test]
async fn recheck_crash_does_not_repeat() {
    let mut k = crash_reboot(Kept::new(&[(C3, -10), (C5, -6)]).await).await;
    k.crashed_during_recheck(&[(C3, -10), (C5, -6)]);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;
    until(&mut h, |s| s.stage == Stage::Monitoring).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(lkg(&k.hwd, C5).await, -5);
    assert_eq!(lkg(&k.hwd, C0).await, 0);
    assert_eq!(
        trial_records(&k.rig),
        [
            (C3.into(), -10, TrialOutcome::Crashed),
            (C5.into(), -6, TrialOutcome::Crashed),
            (C3.into(), -9, TrialOutcome::SteppedBack),
            (C5.into(), -5, TrialOutcome::SteppedBack),
        ]
    );
    let session = k.rig.session();
    assert!(!session.co_recheck);
    assert!(!session.co_recheck_running);
    assert_eq!(session.co_recheck_boot, None);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Crash]);
    assert!(runs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unclean_boot_without_recheck_keeps_old_behaviour() {
    let mut k = crash_reboot(Kept::new(&[(C3, -10), (C5, -6)]).await).await;
    k.session.co_recheck_running = false;
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(lkg(&k.hwd, C3).await, -10);
    assert_eq!(lkg(&k.hwd, C5).await, -6);
    assert!(outcomes(&k.rig).is_empty());
    assert_eq!(k.calls.count("apply_candidate"), 0);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Crash]);
}

#[tokio::test]
async fn recheck_crash_is_stepped_back_once_when_knobs_are_unreadable_at_first() {
    let mut k = crash_reboot(Kept::new(&[(C3, -10)]).await).await;
    k.crashed_during_recheck(&[(C3, -10)]);
    let ran = fail_knobs_once_after(&k);
    ran.store(true, Ordering::SeqCst);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;
    until(&mut h, |s| s.stage == Stage::Monitoring).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(
        trial_records(&k.rig),
        [
            (C3.into(), -10, TrialOutcome::Crashed),
            (C3.into(), -9, TrialOutcome::SteppedBack),
        ]
    );
    let session = k.rig.session();
    assert!(!session.co_recheck);
    assert!(!session.co_recheck_running);
    assert_eq!(session.co_recheck_boot, None);
    assert!(session.co_recheck_kept.is_empty());
    assert!(session.owed_step_backs.is_empty());
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Crash]);
    assert!(runs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn recheck_crash_with_the_co_knobs_absent_is_stepped_back_when_they_return() {
    let mut k = crash_reboot(Kept::new(&[(C3, -10)]).await).await;
    k.crashed_during_recheck(&[(C3, -10)]);
    k.calls.hide_co_knobs(true);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let runs = bench.runs();
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.session().owed_step_backs.is_empty()).await;

    // The crash was told while the knob could not be seen.
    let absent = k.rig.session();
    assert!(!absent.co_recheck);
    assert!(!absent.co_recheck_running);
    assert!(absent.co_recheck_kept.is_empty());
    assert_eq!(
        trial_records(&k.rig),
        [(C3.into(), -10, TrialOutcome::Crashed)]
    );
    assert_eq!(lkg(&k.hwd, C3).await, -10);

    k.calls.hide_co_knobs(false);
    until(&mut h, |_| trial_records(&k.rig).len() == 2).await;
    until(&mut h, |_| k.rig.session().owed_step_backs.is_empty()).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(
        trial_records(&k.rig),
        [
            (C3.into(), -10, TrialOutcome::Crashed),
            (C3.into(), -9, TrialOutcome::SteppedBack),
        ]
    );
    assert!(!k.rig.session().co_recheck);
    assert!(runs.lock().unwrap().is_empty());
}

/// Only on real hardware is a knob that is away looked for less and less.
#[tokio::test]
async fn in_the_simulator_an_absent_core_is_looked_for_at_the_same_pace() {
    let mut k = crash_reboot(Kept::new(&[(C3, -10)]).await).await;
    k.crashed_during_recheck(&[(C3, -10)]);
    k.calls.hide_co_knobs(true);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.session().owed_step_backs.is_empty()).await;
    let (began, before) = (k.rig.clock.now_unix_ms(), k.calls.count("status"));
    until(&mut h, |_| k.rig.clock.now_unix_ms() >= began + 3_600_000).await;
    let retry = crate::executor::config().hwd_retry.as_secs();
    let asked = k.calls.count("status") - before;
    assert!(asked as u64 >= 3_600 / retry / 2, "{asked} every {retry} s");
}

#[tokio::test]
async fn recheck_crash_blames_the_values_stored_not_the_ones_kept_since() {
    // The kept value is nearer factory than the stored one by now.
    let mut k = crash_reboot(Kept::new(&[(C3, -5)]).await).await;
    k.crashed_during_recheck(&[(C3, -10)]);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;
    until(&mut h, |s| s.stage == Stage::Monitoring).await;

    assert_eq!(lkg(&k.hwd, C3).await, -5);
    assert_eq!(
        trial_records(&k.rig),
        [(C3.into(), -10, TrialOutcome::Crashed)]
    );
    assert!(k.rig.session().owed_step_backs.is_empty());
}

/// Every session the store held, oldest first, with the number of trial
/// records the store had at that save.
fn saved_sessions(rig: &Rig) -> Vec<(Session, i64)> {
    let conn = rusqlite::Connection::open(rig.db()).unwrap();
    let mut query = conn
        .prepare("SELECT json, trials FROM saved_sessions ORDER BY id")
        .unwrap();
    query
        .query_map([], |row| {
            let json: String = row.get(0)?;
            Ok((serde_json::from_str(&json).unwrap(), row.get(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Makes the store keep every session saved from now on.
fn keep_saved_sessions(rig: &Rig) {
    rusqlite::Connection::open(rig.db())
        .unwrap()
        .execute_batch(
            "CREATE TABLE saved_sessions (
                 id INTEGER PRIMARY KEY, json TEXT NOT NULL, trials INTEGER NOT NULL);
             CREATE TRIGGER saved_insert AFTER INSERT ON session BEGIN
                 INSERT INTO saved_sessions (json, trials)
                 VALUES (NEW.json, (SELECT count(*) FROM trials));
             END;
             CREATE TRIGGER saved_update AFTER UPDATE ON session BEGIN
                 INSERT INTO saved_sessions (json, trials)
                 VALUES (NEW.json, (SELECT count(*) FROM trials));
             END;",
        )
        .unwrap();
}

/// Only on real hardware is a load noted before it begins.
#[tokio::test]
async fn in_the_simulator_a_load_leaves_no_mark() {
    let k = Kept::new(&[(C3, -10)]).await;
    k.rig.store().save_session(&k.session).unwrap();
    keep_saved_sessions(&k.rig);
    let mut h = k.rig.spawn(k.parts(ScriptedBench::new(Vec::new())));
    k.until_cleared(&mut h).await;
    let saved = saved_sessions(&k.rig);
    assert!(saved.iter().any(|(session, _)| session.co_recheck_running));
    assert!(saved.iter().all(|(session, _)| session.loading.is_none()));
}

#[tokio::test]
async fn the_flags_cleared_by_a_crash_are_saved_with_the_debts_and_records() {
    let mut k = crash_reboot(Kept::new(&[(C3, -10), (C5, -6)]).await).await;
    k.crashed_during_recheck(&[(C3, -10), (C5, -6)]);
    k.rig.store().save_session(&k.session).unwrap();
    keep_saved_sessions(&k.rig);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let mut h = k.rig.spawn(k.parts(bench));
    until(&mut h, |_| !k.rig.consults().is_empty()).await;
    until(&mut h, |s| s.stage == Stage::Monitoring).await;

    let saved = saved_sessions(&k.rig);
    let (first_cleared, records) = saved
        .iter()
        .find(|(session, _)| !session.co_recheck_running)
        .expect("the flags were cleared");
    assert_eq!(first_cleared.owed_step_backs.len(), 2);
    assert!(first_cleared.co_recheck_kept.is_empty());
    assert_eq!(*records, 2);
}

#[tokio::test]
async fn recheck_crash_debt_survives_brain_restart_before_step_back() {
    let mut k = crash_reboot(Kept::new(&[(C3, -10)]).await).await;
    k.crashed_during_recheck(&[(C3, -10)]);
    k.calls.set_failing("reserve_candidate", true);
    k.rig.set_key(Key::Missing);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let mut h = k.spawn(bench);
    until_waiting(&mut h, WaitReason::NoApiKey).await;

    let saved = k.rig.session();
    assert!(!saved.owed_step_backs.is_empty());
    assert!(!saved.co_recheck_running);
    assert_eq!(lkg(&k.hwd, C3).await, -10);
    assert_eq!(
        trial_records(&k.rig),
        [(C3.into(), -10, TrialOutcome::Crashed)]
    );
    h.close().await;

    k.calls.set_failing("reserve_candidate", false);
    k.rig.set_key(Key::Ready);
    let mut bench2 = ScriptedBench::new(Vec::new());
    bench2.set_boot("boot-2");
    let mut h2 = k.rig.spawn(k.parts(bench2));
    until(&mut h2, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert!(k.rig.session().owed_step_backs.is_empty());
    assert_eq!(
        trial_records(&k.rig),
        [
            (C3.into(), -10, TrialOutcome::Crashed),
            (C3.into(), -9, TrialOutcome::SteppedBack),
        ]
    );
}

#[tokio::test]
async fn stale_recheck_mark_uses_boot_id() {
    async fn stop_before_reconcile(
        k: &Kept,
        boot_saved: Option<&str>,
        boot_now: Option<&str>,
    ) -> Session {
        let mut session = k.session.clone();
        session.co_recheck = true;
        session.co_recheck_running = true;
        session.co_recheck_boot = boot_saved.map(str::to_owned);
        k.rig.store().save_session(&session).unwrap();

        let mut bench = ScriptedBench::new(Vec::new());
        if let Some(now) = boot_now {
            bench.set_boot(now);
        }
        let mut exec = k.rig.executor(
            Parts {
                gate: None,
                ..k.parts(bench)
            },
            k.rig.providers(),
        );
        let after_new = k.rig.session();
        let (commands, inbox) = tokio::sync::mpsc::channel(8);
        commands.send(Command::Stop).await.unwrap();
        let mut h = ExecHarness {
            commands,
            status: exec.subscribe(),
            clock: k.rig.clock.clone(),
            task: tokio::spawn(async move { exec.run(inbox).await }),
        };
        until_stopped(&mut h).await;
        h.close().await;
        let after_stop = k.rig.session();
        assert_eq!(after_new.co_recheck_running, after_stop.co_recheck_running);
        assert_eq!(after_new.co_recheck_boot, after_stop.co_recheck_boot);
        assert_eq!(after_new.co_recheck, after_stop.co_recheck);
        after_stop
    }

    let k = Kept::new(&[(C1, -5)]).await;

    // Same boot ID: Executor::new clears the running mark immediately while keeping co_recheck.
    let same = stop_before_reconcile(&k, Some("boot-1"), Some("boot-1")).await;
    assert!(!same.co_recheck_running);
    assert_eq!(same.co_recheck_boot, None);
    assert!(same.co_recheck);

    // Different boot ID: Executor::new and Stop both preserve the running mark.
    let diff = stop_before_reconcile(&k, Some("boot-1"), Some("boot-2")).await;
    assert!(diff.co_recheck_running);
    assert_eq!(diff.co_recheck_boot.as_deref(), Some("boot-1"));
    assert!(diff.co_recheck);

    // Unknown boot ID on either side: Executor::new and Stop both preserve the running mark.
    let no_now = stop_before_reconcile(&k, Some("boot-1"), None).await;
    assert!(no_now.co_recheck_running);
    assert_eq!(no_now.co_recheck_boot.as_deref(), Some("boot-1"));

    let no_saved = stop_before_reconcile(&k, None, Some("boot-2")).await;
    assert!(no_saved.co_recheck_running);
    assert_eq!(no_saved.co_recheck_boot, None);
}

#[tokio::test]
async fn recheck_crash_does_not_blame_factory_cores() {
    let mut k = crash_reboot(Kept::new(&[]).await).await;
    k.crashed_during_recheck(&[]);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert!(outcomes(&k.rig).is_empty());
    assert!(k.rig.session().owed_step_backs.is_empty());
    assert_eq!(k.calls.count("apply_candidate"), 0);
    let session = k.rig.session();
    assert!(!session.co_recheck);
    assert!(!session.co_recheck_running);
    assert_eq!(session.co_recheck_boot, None);
    for core in 0..8 {
        assert_eq!(lkg(&k.hwd, &format!("cpu.co.core{core}")).await, 0);
    }
}

#[tokio::test]
async fn recheck_crash_later_ceiling_snap_rearms_recheck() {
    let mut k = Kept::new(&[(C3, -10)]).await;
    set_highest_goal(&k.hwd).await;
    k.hwd
        .hwd
        .lock()
        .await
        .tick(Instant::now() + Duration::from_secs(3_600));
    keep_boost(&k.hwd, 25).await;
    k.session.goal = Goal::HighestPerformance;
    k.session.plan.as_mut().unwrap().goal = Goal::HighestPerformance;
    k.session.last_event_seq = Some(k.hwd.hwd.lock().await.status().last_event_seq);

    let mut k = crash_reboot(k).await;
    k.hwd.hwd.lock().await.set_goal(Goal::CoolQuiet).unwrap();
    k.session.co_recheck = true;
    k.crashed_during_recheck(&[(C3, -10)]);
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    let mut h = k.spawn_with(Parts {
        gate: None,
        ..k.parts(bench)
    });
    until(&mut h, |_| !k.rig.consults().is_empty()).await;

    assert_eq!(lkg(&k.hwd, C3).await, -9);
    assert_eq!(
        trial_records(&k.rig),
        [
            (C3.into(), -10, TrialOutcome::Crashed),
            (C3.into(), -9, TrialOutcome::SteppedBack),
        ]
    );
    let session = k.rig.session();
    assert!(!session.co_recheck_running);
    assert_eq!(session.co_recheck_boot, None);
    assert!(session.co_recheck);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Crash]);
}

#[tokio::test]
async fn hwd_restart_mid_sweep_does_not_blame_tuned_cores() {
    let k = Kept::new(&[(C3, -10), (C5, -6)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-1");
    let runs = bench.runs();
    let calls = k.calls.clone();
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            calls.inject_event(EventKind::UncleanBootAtLkg {
                lkg_is_factory: false,
            });
        }
    }));
    let mut h = k.spawn(bench);
    until(&mut h, |_| !k.rig.consults().is_empty()).await;
    until(&mut h, |s| s.stage == Stage::Monitoring).await;

    assert_eq!(runs.lock().unwrap().len(), 1);
    assert_eq!(k.rig.consults()[0].reasons, [ConsultReason::Crash]);
    assert!(outcomes(&k.rig).is_empty());
    assert_eq!(lkg(&k.hwd, C3).await, -10);
    assert_eq!(lkg(&k.hwd, C5).await, -6);
    let session = k.rig.session();
    assert!(!session.co_recheck);
    assert!(!session.co_recheck_running);
    assert_eq!(session.co_recheck_boot, None);
}

#[tokio::test]
async fn recheck_saves_boot_id_before_first_load_and_clears_on_finish() {
    // Part 1: Crash during first load preserves co_recheck_running and co_recheck_boot.
    let k = Kept::new(&[(C1, -5)]).await;
    let crashed = Observation {
        interrupted: Some(Interrupt::Crashed),
        ..seen(LIGHT, Some(1), Vec::new(), 0)
    };
    let mut bench = ScriptedBench::new(vec![Ok(crashed)]);
    bench.set_boot("boot-1");
    let (seen_at_load, db) = (Arc::new(Mutex::new(None)), k.rig.db());
    let at_load = seen_at_load.clone();
    bench.on_run(Box::new(move |_| {
        let session = HistoryStore::open(&db).unwrap().load_session().unwrap();
        *at_load.lock().unwrap() = session.map(|s| (s.co_recheck_running, s.co_recheck_boot));
    }));
    let ExecHarness { commands, task, .. } = k.spawn(bench);
    let outcome = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap();
    drop(commands);

    assert_eq!(outcome, ExecOutcome::MachineCrashed);
    assert_eq!(
        *seen_at_load.lock().unwrap(),
        Some((true, Some("boot-1".into())))
    );
    let crashed_session = k.rig.session();
    assert!(crashed_session.co_recheck);
    assert!(crashed_session.co_recheck_running);
    assert_eq!(crashed_session.co_recheck_boot.as_deref(), Some("boot-1"));

    // Part 2: Clean sweep saves co_recheck_boot before load and clears it on finish.
    let k = Kept::new(&[(C1, -5)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-1");
    let (seen_during_sweep, db) = (Arc::new(Mutex::new(Vec::new())), k.rig.db());
    let at_sweep = seen_during_sweep.clone();
    bench.on_run(Box::new(move |_| {
        let session = HistoryStore::open(&db).unwrap().load_session().unwrap();
        at_sweep
            .lock()
            .unwrap()
            .push(session.and_then(|s| s.co_recheck_boot));
    }));
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(
        *seen_during_sweep.lock().unwrap(),
        vec![Some("boot-1".into()), Some("boot-1".into())]
    );
    let finished = k.rig.session();
    assert!(!finished.co_recheck);
    assert!(!finished.co_recheck_running);
    assert_eq!(finished.co_recheck_boot, None);

    // Part 3: Stopping mid-sweep avoids reconcile() and still clears co_recheck_boot in recheck_co.
    let k = Kept::new(&[(C1, -5)]).await;
    k.rig.store().save_session(&k.session).unwrap();
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("boot-1");
    let db = k.rig.db();
    let seen_before_stop = Arc::new(Mutex::new(None));
    let seen_clone = seen_before_stop.clone();
    let (commands, inbox) = tokio::sync::mpsc::channel(8);
    let stop_tx = Mutex::new(Some(commands.clone()));
    bench.on_run(Box::new(move |_| {
        let session = HistoryStore::open(&db).unwrap().load_session().unwrap();
        *seen_clone.lock().unwrap() = session.and_then(|s| s.co_recheck_boot);
        if let Some(tx) = stop_tx.lock().unwrap().take() {
            tx.try_send(Command::Stop).unwrap();
        }
    }));
    let mut exec = k.rig.executor(k.parts(bench), k.rig.providers());
    let mut h = ExecHarness {
        commands,
        status: exec.subscribe(),
        clock: k.rig.clock.clone(),
        task: tokio::spawn(async move { exec.run(inbox).await }),
    };
    until_stopped(&mut h).await;
    h.close().await;

    assert_eq!(*seen_before_stop.lock().unwrap(), Some("boot-1".into()));
    let stopped = k.rig.session();
    assert!(stopped.co_recheck);
    assert!(!stopped.co_recheck_running);
    assert_eq!(stopped.co_recheck_boot, None);
}

#[tokio::test]
async fn the_values_under_test_are_stored_with_the_mark_and_stay_after_a_crash() {
    let k = Kept::new(&[(C3, -10), (C5, -6)]).await;
    let crashed = Observation {
        interrupted: Some(Interrupt::Crashed),
        ..seen(LIGHT, Some(3), Vec::new(), 0)
    };
    let mut bench = ScriptedBench::new(vec![Ok(crashed)]);
    let (stored, db) = (Arc::new(Mutex::new(None)), k.rig.db());
    let at_first_load = stored.clone();
    bench.on_run(Box::new(move |_| {
        let session = HistoryStore::open(&db).unwrap().load_session().unwrap();
        *at_first_load.lock().unwrap() = session.map(|s| s.co_recheck_kept);
    }));
    let ExecHarness { commands, task, .. } = k.spawn(bench);
    let outcome = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap();
    drop(commands);

    let tested = [
        KnobChange {
            knob: id(C3),
            value: -10,
        },
        KnobChange {
            knob: id(C5),
            value: -6,
        },
    ];
    assert_eq!(outcome, ExecOutcome::MachineCrashed);
    assert_eq!(stored.lock().unwrap().as_deref(), Some(&tested[..]));
    assert_eq!(k.rig.session().co_recheck_kept, tested);
}

#[tokio::test]
async fn a_finished_sweep_forgets_the_values_under_test() {
    let k = Kept::new(&[(C3, -10)]).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let (stored, db) = (Arc::new(Mutex::new(Vec::new())), k.rig.db());
    let during = stored.clone();
    bench.on_run(Box::new(move |_| {
        let session = HistoryStore::open(&db).unwrap().load_session().unwrap();
        during
            .lock()
            .unwrap()
            .push(session.map(|s| s.co_recheck_kept.len()));
    }));
    let mut h = k.spawn(bench);
    k.until_cleared(&mut h).await;

    assert_eq!(*stored.lock().unwrap(), [Some(1), Some(1)]);
    assert!(k.rig.session().co_recheck_kept.is_empty());
}

/// With a ceiling to re-test but no tuned core, a step while the model is
/// blocked goes through a round of monitoring: its wait ends with the block,
/// so the model is asked again at the retry time, not a monitoring round later.
#[tokio::test]
async fn a_round_of_monitoring_ends_when_a_short_model_block_does() {
    let clock: Arc<Mutex<Option<Arc<ManualClock>>>> = Arc::default();
    let asked: Arc<Mutex<Vec<u64>>> = Arc::default();
    let (c2, a2) = (clock.clone(), asked.clone());
    let model = aituner_ai::testing::FakeProvider::responder(
        move |request: &aituner_ai::CompletionRequest| {
            if request.purpose == aituner_ai::Purpose::Decision {
                if let Some(clock) = &*c2.lock().unwrap() {
                    a2.lock().unwrap().push(clock.now_unix_ms());
                }
                return Err(aituner_ai::AiError::Unreachable("down".into()));
            }
            crate::executor::good_model(request)
        },
    );
    let mut k = Kept::with_model(model, SimHwdOptions::default(), &[]).await;
    k.session.pending_reasons = vec![ConsultReason::Scheduled];
    k.session.next_consult_minutes = Some(5);
    *clock.lock().unwrap() = Some(k.rig.clock.clone());
    let mut parts = k.parts(ScriptedBench::new(Vec::new()));
    parts.cfg.no_connection_retry = Duration::from_secs(7 * 60);
    let mut h = k.spawn_with(parts);
    until(&mut h, |_| asked.lock().unwrap().len() >= 6).await;
    h.close().await;
    let asked = asked.lock().unwrap().clone();
    assert!(k.rig.session().co_recheck);
    for pair in asked.windows(2) {
        assert_eq!(pair[1] - pair[0], 7 * 60_000, "{asked:?}");
    }
}
