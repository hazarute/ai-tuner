//! Raising boost: only under `highest_performance`, only while the user is
//! away, only with one core under a light load, and only as long as the clock
//! the core reaches keeps rising.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::{ConsultReason, MetricSummary, RejectReason, Rejected};
use aituner_brain::{
    BenchRun, Clock, Command, HwdClient, IdleGate, Observation, Session, SocketHwdClient,
};
use aituner_platform::Activity;
use aituner_schema::{
    CoreSelector, Goal, KnobChange, KnobId, PatternKind, PlannedPattern, TestMode, WaitReason,
};

use crate::executor::{
    Answer, Parts, Rig, START_MS, decision, until, until_planned, until_stopped, until_waiting,
};
use crate::support::{
    CountingHwd, ExecHarness, FakeActivity, FakeAwake, ScriptedBench, SimHwd, clean_observation,
};
use crate::trial::{consulting, planned, set, with_trial};

/// The boost knob of the simulator.
pub(crate) const SIM: &str = "cpu.boost_override_mhz";
/// The boost knob of the real module.
const REAL: &str = "cpu.boost_limit_mhz";
pub(crate) const REAL_BOOST: &str = REAL;
/// Longer than the daemon waits before it counts a kept value as stable.
const PAST_THE_WINDOW: Duration = Duration::from_secs(3_600);

fn id(name: &str) -> KnobId {
    name.parse().unwrap()
}

fn light_core_3() -> PlannedPattern {
    PlannedPattern {
        kind: PatternKind::CpuSingleCoreLight,
        core: CoreSelector::One(3),
        minutes: 1,
        period_ms: None,
    }
}

/// Makes `session` one that tunes boost under `highest_performance` while the
/// user is away.
fn under_highest(mut session: Session) -> Session {
    session.goal = Goal::HighestPerformance;
    session.test_mode = TestMode::IdleOnly;
    let plan = session.plan.as_mut().unwrap();
    plan.goal = Goal::HighestPerformance;
    plan.phases[0].test.mode = TestMode::IdleOnly;
    plan.phases[0].test.patterns = vec![light_core_3()];
    session
}

/// A trial of `value` on the boost knob called `knob`.
pub(crate) fn boost_trial(seq: u64, knob: &str, value: i32) -> Session {
    under_highest(with_trial(seq, &[(knob, value)]))
}

/// No trial yet: the model is asked first.
fn boost_question(seq: u64) -> Session {
    let mut session = under_highest(planned(seq, &[SIM]));
    session.pending_reasons = vec![ConsultReason::Scheduled];
    session
}

fn raise(value: i32) -> Answer {
    Ok(decision(&format!("[{}]", set(SIM, value)), ""))
}

pub(crate) async fn set_highest_goal(hwd: &SimHwd) -> u64 {
    let mut core = hwd.hwd.lock().await;
    core.set_goal(Goal::HighestPerformance).unwrap();
    core.status().last_event_seq
}

/// Keeps `value` of the simulator's boost knob before the brain starts.
pub(crate) async fn keep_boost(hwd: &SimHwd, value: i32) {
    let mut core = hwd.hwd.lock().await;
    let changes = [KnobChange {
        knob: id(SIM),
        value,
    }];
    core.apply_candidate(&changes, Instant::now()).unwrap();
    core.promote_candidate(Instant::now()).unwrap();
    core.tick(Instant::now() + PAST_THE_WINDOW);
}

/// A client of `hwd` that lets the daemon's stability window pass whenever it
/// is asked for its status with no candidate on the hardware.
pub(crate) fn settled(hwd: &SimHwd) -> Arc<CountingHwd> {
    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let core = hwd.hwd.clone();
    client.on_call(
        "status",
        Box::new(move || {
            if let Ok(mut core) = core.try_lock()
                && !core.status().candidate_active
            {
                core.tick(Instant::now() + PAST_THE_WINDOW);
            }
        }),
    );
    client
}

/// What a light run on core 3 shows when `metric` reached `mhz`.
fn reading_of(metric: &str, mhz: f64) -> Observation {
    let run = BenchRun {
        phase_id: "co".into(),
        kind: PatternKind::CpuSingleCoreLight,
        cpu: Some(3),
        period_ms: None,
        duration: Duration::from_secs(60),
        sampling: Duration::from_secs(1),
        metrics: Vec::new(),
        load: true,
    };
    let mut seen = clean_observation(&run);
    seen.window.metrics = vec![MetricSummary {
        metric: metric.parse().unwrap(),
        min: 400.0,
        avg: 4_000.0,
        max: mhz + 20.0,
        p95: mhz,
    }];
    seen
}

fn reading(mhz: f64) -> Observation {
    reading_of("cpu.core3.freq_mhz", mhz)
}

/// A bench whose runs reach `clocks` in turn.
pub(crate) fn clocked(clocks: &[f64]) -> ScriptedBench {
    ScriptedBench::new(clocks.iter().map(|&mhz| Ok(reading(mhz))).collect())
}

/// An executor whose user is away.
pub(crate) fn spawn_away(
    rig: &Rig,
    hwd: &SimHwd,
    client: Arc<dyn HwdClient>,
    bench: ScriptedBench,
) -> ExecHarness {
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    rig.spawn(Parts {
        hwd: client,
        bench: Box::new(bench),
        gate: Some(IdleGate::new(user, Arc::new(FakeAwake::default()))),
        ..rig.parts(hwd)
    })
}

fn refused(knob: &str, value: i32, reason: RejectReason) -> Rejected {
    Rejected::Action {
        knob: id(knob),
        value,
        reason,
    }
}

/// Every refusal the model was told of, in order.
fn told(rig: &Rig) -> Vec<Rejected> {
    rig.consults()
        .into_iter()
        .flat_map(|context| context.rejections)
        .collect()
}

#[tokio::test]
async fn boost_gain_updates_best() {
    let (rig, hwd) = Rig::new(consulting(vec![raise(50)])).await;
    let seq = set_highest_goal(&hwd).await;
    rig.store()
        .save_session(&boost_trial(seq, SIM, 25))
        .unwrap();
    let client = settled(&hwd);
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_480.0, 5_505.0]));
    until_planned(&mut h).await;

    let session = rig.session();
    assert_eq!(session.boost_best_mhz, Some(5_505));
    assert!(!session.boost_plateau);
    assert_eq!(client.count("apply_candidate"), 2);
    assert_eq!(hwd.sim.value(&id(SIM)), 50);
}

#[tokio::test]
async fn boost_plateau_stops_climb() {
    let (rig, hwd) = Rig::new(consulting(vec![raise(50)])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_trial(seq, SIM, 25);
    session.boost_best_mhz = Some(5_505);
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_510.0]));
    until_planned(&mut h).await;

    let session = rig.session();
    assert!(session.boost_plateau);
    assert_eq!(session.boost_best_mhz, Some(5_505));
    assert_eq!(client.count("apply_candidate"), 1);
    assert_eq!(hwd.sim.value(&id(SIM)), 25);
    assert_eq!(told(&rig), [refused(SIM, 50, RejectReason::BoostPlateau)]);
}

#[tokio::test]
async fn boost_gain_of_the_threshold_keeps_climbing() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_trial(seq, SIM, 25);
    session.boost_best_mhz = Some(5_505);
    rig.store().save_session(&session).unwrap();
    let mut h = spawn_away(&rig, &hwd, settled(&hwd), clocked(&[5_515.0]));
    until_planned(&mut h).await;

    let session = rig.session();
    assert_eq!(session.boost_best_mhz, Some(5_515));
    assert!(!session.boost_plateau);
}

#[tokio::test]
async fn boost_without_clock_reading_stops() {
    for seen in [
        // No metric at all, and only the clock of a core that was not tested.
        ScriptedBench::new(Vec::new()),
        ScriptedBench::new(vec![Ok(reading_of("cpu.core0.freq_mhz", 5_600.0))]),
        ScriptedBench::new(vec![Ok(reading(f64::NAN))]),
    ] {
        let (rig, hwd) = Rig::new(consulting(vec![raise(50)])).await;
        let seq = set_highest_goal(&hwd).await;
        rig.store()
            .save_session(&boost_trial(seq, SIM, 25))
            .unwrap();
        let client = settled(&hwd);
        let mut h = spawn_away(&rig, &hwd, client.clone(), seen);
        until_planned(&mut h).await;

        let session = rig.session();
        assert!(session.boost_plateau);
        assert_eq!(session.boost_best_mhz, None);
        assert_eq!(client.count("apply_candidate"), 1);
        assert_eq!(told(&rig), [refused(SIM, 50, RejectReason::BoostPlateau)]);
    }
}

/// The plan may name the metrics to sample; the gain rule needs the clock of
/// the tested core all the same.
#[tokio::test]
async fn boost_run_samples_the_clock_the_plan_left_out() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_trial(seq, SIM, 25);
    session.plan.as_mut().unwrap().phases[0].sampling.metrics = vec!["cpu.temp_c".parse().unwrap()];
    rig.store().save_session(&session).unwrap();
    let bench = clocked(&[5_480.0]);
    let runs = bench.runs();
    let mut h = spawn_away(&rig, &hwd, settled(&hwd), bench);
    until_planned(&mut h).await;

    let sampled: Vec<String> = runs.lock().unwrap()[0]
        .metrics
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(sampled, ["cpu.temp_c", "cpu.core3.freq_mhz"]);
}

#[tokio::test]
async fn plateau_resets_on_goal_change() {
    for (goal, kept) in [(Goal::CoolQuiet, false), (Goal::HighestPerformance, true)] {
        let (rig, hwd) = Rig::new(consulting(vec![])).await;
        let seq = set_highest_goal(&hwd).await;
        let mut session = under_highest(planned(seq, &[SIM]));
        session.user_stopped = true;
        session.boost_best_mhz = Some(5_505);
        session.boost_plateau = true;
        rig.store().save_session(&session).unwrap();
        let mut h = rig.spawn(rig.parts(&hwd));
        // Another test mode alone says nothing new about the clock.
        h.send(Command::Start {
            goal,
            test_mode: TestMode::NormalUse,
        })
        .await;
        until(&mut h, |s| s.test_mode == Some(TestMode::NormalUse)).await;
        h.close().await;

        let session = rig.session();
        assert_eq!(session.boost_plateau, kept, "{goal:?}");
        assert_eq!(session.boost_best_mhz, kept.then_some(5_505), "{goal:?}");
    }
}

#[tokio::test]
async fn boost_gain_is_forgotten_after_a_factory_reset() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = under_highest(planned(seq, &[SIM]));
    session.boost_best_mhz = Some(5_505);
    session.boost_plateau = true;
    rig.store().save_session(&session).unwrap();
    hwd.hwd.lock().await.factory_reset().unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    until_stopped(&mut h).await;
    h.close().await;

    let session = rig.session();
    assert!(!session.boost_plateau);
    assert_eq!(session.boost_best_mhz, None);
}

/// Keeps `value` by hand as soon as the brain has had a candidate promoted,
/// before it next reads the knobs.
fn keep_by_hand_after_the_promotion(client: &CountingHwd, hwd: &SimHwd, value: i32) {
    let promoted = Arc::new(AtomicBool::new(false));
    let seen = promoted.clone();
    client.on_call(
        "promote",
        Box::new(move || seen.store(true, Ordering::SeqCst)),
    );
    let core = hwd.hwd.clone();
    client.on_call(
        "knobs",
        Box::new(move || {
            if promoted.swap(false, Ordering::SeqCst) {
                let mut core = core.try_lock().unwrap();
                let changes = [KnobChange {
                    knob: id(SIM),
                    value,
                }];
                core.apply_candidate(&changes, Instant::now()).unwrap();
                core.promote_candidate(Instant::now()).unwrap();
            }
        }),
    );
}

/// Whoever lowers the kept value, what the clock has shown stays: otherwise a
/// step down and two up would climb past the point where the clock stopped.
#[tokio::test]
async fn boost_gain_stays_after_a_lowering_by_hand() {
    let (rig, hwd) = Rig::new(consulting(vec![raise(25)])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_trial(seq, SIM, 25);
    session.boost_best_mhz = Some(5_505);
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    keep_by_hand_after_the_promotion(&client, &hwd, 0);
    // The step to 25 finds no higher clock.
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_505.0, 5_505.0]));
    until_planned(&mut h).await;

    assert_eq!(client.count("apply_candidate"), 1);
    assert_eq!(hwd.sim.value(&id(SIM)), 0);
    assert_eq!(told(&rig), [refused(SIM, 25, RejectReason::BoostPlateau)]);
    let session = rig.session();
    assert_eq!(session.boost_best_mhz, Some(5_505));
    assert!(session.boost_plateau);
}

/// A step already waiting is judged by the same memory.
#[tokio::test]
async fn boost_gain_stays_for_a_waiting_step_after_a_drop() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_trial(seq, REAL, 25);
    session.boost_best_mhz = Some(5_505);
    session.boost_plateau = true;
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    client.pretend_real_hardware();
    client.pretend_ryzen_boost();
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_400.0]));
    until_planned(&mut h).await;

    assert_eq!(client.count("apply_candidate"), 0);
    assert_eq!(told(&rig), [refused(REAL, 25, RejectReason::BoostPlateau)]);
    assert_eq!(rig.session().boost_best_mhz, Some(5_505));
}

#[tokio::test]
async fn boost_lowered_by_a_trial_keeps_the_gain() {
    let (rig, hwd) = Rig::new(consulting(vec![raise(0)])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_trial(seq, SIM, 25);
    session.boost_best_mhz = Some(5_505);
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    // The step to 25 finds no higher clock, then the model steps back.
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_505.0, 5_300.0]));
    until_planned(&mut h).await;

    assert_eq!(client.count("apply_candidate"), 2);
    assert_eq!(hwd.sim.value(&id(SIM)), 0);
    let session = rig.session();
    assert!(session.boost_plateau);
    assert_eq!(session.boost_best_mhz, Some(5_505));
}

/// A step down is not judged for gain, though its clock is lower.
#[tokio::test]
async fn boost_lowering_is_not_judged_for_gain() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    set_highest_goal(&hwd).await;
    keep_boost(&hwd, 25).await;
    // The raise to 25 was kept and judged before this session's last look.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut session = boost_trial(seq, SIM, 0);
    session.trial.as_mut().unwrap().base = [(id(SIM), 25)].into();
    session.boost_best_mhz = Some(5_505);
    rig.store().save_session(&session).unwrap();
    let mut h = spawn_away(&rig, &hwd, settled(&hwd), clocked(&[5_300.0]));
    until_planned(&mut h).await;

    let session = rig.session();
    assert_eq!(hwd.sim.value(&id(SIM)), 0);
    assert!(!session.boost_plateau);
    assert_eq!(session.boost_best_mhz, Some(5_505));
}

/// The plateau is reached by a trial, then the model keeps stepping down and
/// up again. Every clock reading stays where it was.
#[tokio::test]
async fn boost_does_not_ratchet_past_the_plateau() {
    let steps = [25, 50, 75, 50, 75, 100].map(raise).to_vec();
    let (rig, hwd) = Rig::new(consulting(steps)).await;
    let seq = set_highest_goal(&hwd).await;
    keep_boost(&hwd, 25).await;
    let mut session = boost_trial(seq, SIM, 50);
    session.trial.as_mut().unwrap().base = [(id(SIM), 25)].into();
    session.boost_best_mhz = Some(5_500);
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_500.0; 8]));
    until_planned(&mut h).await;

    // The step that found the plateau and the step down; no step up after.
    assert_eq!(client.count("apply_candidate"), 2);
    assert_eq!(hwd.sim.value(&id(SIM)), 25);
    let session = rig.session();
    assert!(session.boost_plateau);
    assert_eq!(session.boost_best_mhz, Some(5_500));
    assert_eq!(told(&rig).len(), 5);
}

/// A lowered boost that goes back to factory is no step of the climb.
#[tokio::test]
async fn boost_back_to_factory_is_not_a_step_of_the_climb() {
    let (rig, hwd) = Rig::new(consulting(vec![raise(75)])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_trial(seq, SIM, 50);
    session.boost_best_mhz = Some(5_505);
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    client.pretend_boost_factory(50);
    // No higher clock at factory, then a gain with the step above it.
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_400.0, 5_600.0]));
    until_planned(&mut h).await;

    assert_eq!(told(&rig), []);
    assert_eq!(client.count("apply_candidate"), 2);
    assert_eq!(hwd.sim.value(&id(SIM)), 75);
    let session = rig.session();
    assert!(!session.boost_plateau);
    assert_eq!(session.boost_best_mhz, Some(5_600));
}

/// Nor is one that somebody else kept, seen in the daemon's log.
#[tokio::test]
async fn boost_kept_at_factory_by_hand_does_not_stop_the_climb() {
    let (rig, hwd) = Rig::new(consulting(vec![raise(75)])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_question(seq);
    session.boost_best_mhz = Some(5_505);
    rig.store().save_session(&session).unwrap();
    keep_boost(&hwd, 50).await;
    let client = settled(&hwd);
    client.pretend_boost_factory(50);
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_600.0]));
    until_planned(&mut h).await;

    assert_eq!(told(&rig), []);
    assert_eq!(client.count("apply_candidate"), 1);
    assert_eq!(hwd.sim.value(&id(SIM)), 75);
    assert!(!rig.session().boost_plateau);
}

/// A step decided at `base` toward `value`, after which boost was lowered to
/// `by_hand` and kept, on real hardware with factory 50.
async fn lowered_by_hand_and_kept(base: i32, value: i32, by_hand: i32) -> Real {
    let nothing = || Ok(decision("[]", ""));
    let (rig, hwd) = Rig::new(consulting((0..200).map(|_| nothing()).collect())).await;
    set_highest_goal(&hwd).await;
    keep_boost(&hwd, base).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut session = boost_trial(seq, REAL, value);
    session.trial.as_mut().unwrap().base = [(id(REAL), base)].into();
    rig.store().save_session(&session).unwrap();
    keep_boost(&hwd, by_hand).await;
    let client = settled(&hwd);
    client.pretend_real_hardware();
    client.pretend_ryzen_boost();
    client.pretend_boost_factory(50);
    Real { rig, hwd, client }
}

#[tokio::test]
async fn real_boost_lowered_and_kept_by_hand_is_not_overwritten() {
    let real = lowered_by_hand_and_kept(25, 50, 0).await;
    real.assert_refused_as_lowered(REAL).await;
    // Asked about it at once; the reason was told once.
    assert_eq!(real.rig.consults()[0].reasons, [ConsultReason::Rejected]);
}

#[tokio::test]
async fn real_power_limit_lowered_and_kept_by_hand_is_not_overwritten() {
    const PPT: &str = "cpu.ppt_w";
    let real = lowered_by_hand_and_kept(25, 50, 0).await;
    let mut session = real.rig.session();
    let trial = session.trial.as_mut().unwrap();
    trial.changes[0].knob = id(PPT);
    trial.base = [(id(PPT), 25)].into();
    session.plan.as_mut().unwrap().phases[0].knobs = vec![id(PPT)];
    real.rig.store().save_session(&session).unwrap();
    real.client.pretend_boost_is_ppt();
    real.assert_refused_as_lowered(PPT).await;
}

/// A trial put off for want of use starts again from what is kept then, and
/// still does not undo what the user did meanwhile.
#[tokio::test]
async fn real_boost_lowered_by_hand_is_not_overwritten_by_a_deferred_trial() {
    let real = lowered_by_hand_and_kept(25, 50, 0).await;
    let mut session = real.rig.session();
    session.test_mode = TestMode::NormalUse;
    session.plan.as_mut().unwrap().phases[0].test.mode = TestMode::NormalUse;
    session.deferred_trial = session.trial.take();
    real.rig.store().save_session(&session).unwrap();
    real.assert_refused_as_lowered(REAL).await;
}

#[tokio::test]
async fn real_boost_below_the_hand_lowered_one_is_still_tried() {
    let real = lowered_by_hand_and_kept(50, 0, 25).await;
    real.run_until(|| real.hwd.sim.value(&id(SIM)) == 0 && !real.rig.consults().is_empty())
        .await;
    // The measurement at factory values, then the trial.
    assert_eq!(real.client.count("apply_candidate"), 2);
    assert_eq!(real.hwd.sim.value(&id(SIM)), 0);
    assert!(!told(&real.rig).iter().any(|r| matches!(
        r,
        Rejected::Action {
            reason: RejectReason::LoweredSinceDecided,
            ..
        }
    )));
}

#[tokio::test]
async fn boost_raise_in_normal_use_is_refused_at_the_decision() {
    let (rig, hwd) = Rig::new(consulting(vec![raise(25)])).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = boost_question(seq);
    session.test_mode = TestMode::NormalUse;
    session.plan.as_mut().unwrap().phases[0].test.mode = TestMode::NormalUse;
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[]));
    until_planned(&mut h).await;

    assert_eq!(client.count("apply_candidate"), 0);
    assert_eq!(
        told(&rig),
        [refused(SIM, 25, RejectReason::BoostNeedsTestLoad)]
    );
}

#[tokio::test]
async fn boost_step_waits_for_stable_lkg() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = set_highest_goal(&hwd).await;
    rig.store()
        .save_session(&boost_trial(seq, SIM, 25))
        .unwrap();
    let client = settled(&hwd);
    client.pretend_lkg_stable_in(Some(120));
    let applied_at = Arc::new(Mutex::new(None));
    let (at, clock) = (applied_at.clone(), rig.clock.clone());
    client.on_call(
        "apply_candidate",
        Box::new(move || {
            at.lock().unwrap().get_or_insert(clock.now_unix_ms());
        }),
    );
    let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[5_480.0]));
    until_waiting(&mut h, WaitReason::LkgSettling).await;
    assert_eq!(client.count("apply_candidate"), 0);
    assert_eq!(rig.requests(), 0, "the wait costs no consultation");

    client.pretend_lkg_stable_in(None);
    until_planned(&mut h).await;
    assert_eq!(client.count("apply_candidate"), 1);
    assert_eq!(hwd.sim.value(&id(SIM)), 25);
    assert!(applied_at.lock().unwrap().unwrap() >= START_MS + 120_000);
    // The model heard of the trial only, not of the wait.
    assert_eq!(rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
}

/// A session with a boost trial on what looks like real hardware.
struct Real {
    rig: Rig,
    hwd: SimHwd,
    client: Arc<CountingHwd>,
}

impl Real {
    /// `change` alters the session in which every condition for a boost step
    /// is met; `kept` is the boost value the daemon keeps beforehand.
    async fn new(kept: i32, value: i32, change: impl FnOnce(&mut Session)) -> Self {
        let (rig, hwd) = Rig::new(consulting(vec![])).await;
        set_highest_goal(&hwd).await;
        if kept != 0 {
            keep_boost(&hwd, kept).await;
        }
        // What is kept was kept, and judged, before this session's last look.
        let seq = hwd.hwd.lock().await.status().last_event_seq;
        let mut session = boost_trial(seq, REAL, value);
        session.trial.as_mut().unwrap().base = [(id(REAL), kept)].into();
        change(&mut session);
        rig.store().save_session(&session).unwrap();
        let client = settled(&hwd);
        client.pretend_real_hardware();
        client.pretend_ryzen_boost();
        Self { rig, hwd, client }
    }

    async fn run(&self) {
        let bench = clocked(&[5_480.0]);
        let mut h = spawn_away(&self.rig, &self.hwd, self.client.clone(), bench);
        until_planned(&mut h).await;
    }

    /// For a model that finishes nothing: a boost limit kept below factory
    /// would have to be measured first.
    async fn run_until(&self, met: impl FnMut() -> bool) {
        let bench = clocked(&[5_480.0]);
        let h = spawn_away(&self.rig, &self.hwd, self.client.clone(), bench);
        crate::limit_slot::wait_for(met).await;
        h.close().await;
    }

    /// The step to 50 that was decided before the user lowered the limit to 0.
    async fn assert_refused_as_lowered(&self, knob: &str) {
        self.run_until(|| self.rig.consults().len() > 1).await;
        assert_eq!(self.client.count("apply_candidate"), 0);
        assert_eq!(self.hwd.sim.value(&id(SIM)), 0);
        let reason = RejectReason::LoweredSinceDecided;
        assert_eq!(told(&self.rig), [refused(knob, 50, reason)]);
    }

    async fn assert_refused(&self, value: i32, reason: RejectReason) {
        self.run().await;
        assert_eq!(self.client.count("apply_candidate"), 0, "{reason:?}");
        assert_eq!(told(&self.rig), [refused(REAL, value, reason)]);
    }
}

#[tokio::test]
async fn real_boost_step_is_tried_when_every_condition_holds() {
    for (kept, value) in [(0, 25), (25, 50)] {
        let real = Real::new(kept, value, |_| {}).await;
        real.run().await;
        assert_eq!(real.client.count("apply_candidate"), 1);
        assert_eq!(real.hwd.sim.value(&id(SIM)), value);
        assert_eq!(real.rig.session().boost_best_mhz, Some(5_480));
    }
}

#[tokio::test]
async fn real_boost_raise_stays_refused_outside_highest_performance() {
    let real = Real::new(0, 25, |s| s.goal = Goal::CoolPerformance).await;
    real.assert_refused(25, RejectReason::RealHardwareAutomaticBoostIncrease)
        .await;
}

#[tokio::test]
async fn real_boost_raise_stays_refused_in_normal_use() {
    let real = Real::new(0, 25, |s| s.test_mode = TestMode::NormalUse).await;
    real.assert_refused(25, RejectReason::BoostNeedsTestLoad)
        .await;
}

#[tokio::test]
async fn real_boost_raise_stays_refused_without_a_single_core_light_run() {
    let real = Real::new(0, 25, |s| {
        s.plan.as_mut().unwrap().phases[0].test.patterns[0].kind = PatternKind::CpuAllCoreHeavy;
    })
    .await;
    real.assert_refused(25, RejectReason::BoostNeedsTestLoad)
        .await;
}

#[tokio::test]
async fn real_boost_raise_stays_refused_after_a_plateau() {
    let real = Real::new(0, 25, |s| s.boost_plateau = true).await;
    real.assert_refused(25, RejectReason::BoostPlateau).await;
}

/// Boost was lowered by hand after the step was decided. Neither the step nor
/// the cleanup after it may raise the value again.
#[tokio::test]
async fn real_boost_lowered_by_hand_stays_lowered() {
    for value in [25, 50] {
        let real = Real::new(25, value, |_| {}).await;
        real.hwd
            .hwd
            .lock()
            .await
            .apply_candidate(
                &[KnobChange {
                    knob: id(SIM),
                    value: 0,
                }],
                Instant::now(),
            )
            .unwrap();
        // Asked about only once the candidate of the user is gone, so the
        // refusal is what the run ends on.
        let bench = clocked(&[5_480.0]);
        let mut h = spawn_away(&real.rig, &real.hwd, real.client.clone(), bench);
        until(&mut h, |_| real.rig.requests() > 0).await;
        h.close().await;

        assert_eq!(real.client.count("apply_candidate"), 0);
        assert_eq!(
            told(&real.rig)[0],
            refused(
                REAL,
                value,
                RejectReason::RealHardwareAutomaticBoostIncrease
            )
        );
        assert_eq!(real.hwd.sim.value(&id(SIM)), 0);
        assert!(real.hwd.hwd.lock().await.status().candidate_active);
    }
}

/// The same while the step is on the hardware: what takes the step back must
/// not write over the value of the user.
#[tokio::test]
async fn real_boost_cleanup_leaves_a_manual_lowering_in_place() {
    let real = Real::new(25, 50, |_| {}).await;
    let mut bench = clocked(&[5_480.0]);
    let core = real.hwd.hwd.clone();
    bench.on_run(Box::new(move |_| {
        core.try_lock()
            .unwrap()
            .apply_candidate(
                &[KnobChange {
                    knob: id(SIM),
                    value: 0,
                }],
                Instant::now(),
            )
            .unwrap();
    }));
    let mut h = spawn_away(&real.rig, &real.hwd, real.client.clone(), bench);
    until_planned(&mut h).await;

    assert_eq!(real.client.count("apply_candidate"), 1);
    assert_eq!(real.client.count("promote"), 0);
    assert_eq!(real.hwd.sim.value(&id(SIM)), 0);
    assert!(real.hwd.hwd.lock().await.status().candidate_active);
}

#[tokio::test]
async fn real_co_undervolt_in_normal_use_is_refused_at_the_decision() {
    const C0: &str = "cpu.co.core0";
    for real in [false, true] {
        let answer = Ok(decision(&format!("[{}]", set(C0, -5)), ""));
        let (rig, hwd) = Rig::new(consulting(vec![answer])).await;
        let seq = set_highest_goal(&hwd).await;
        let mut session = planned(seq, &[C0]);
        session.goal = Goal::HighestPerformance;
        session.plan.as_mut().unwrap().goal = Goal::HighestPerformance;
        session.pending_reasons = vec![ConsultReason::Scheduled];
        rig.store().save_session(&session).unwrap();
        let client = settled(&hwd);
        if real {
            client.pretend_real_hardware();
        }
        let mut h = spawn_away(&rig, &hwd, client.clone(), clocked(&[]));
        until_planned(&mut h).await;

        let expected = real.then(|| refused(C0, -5, RejectReason::CoNeedsTestLoad));
        assert_eq!(told(&rig), Vec::from_iter(expected), "{real}");
        assert_eq!(client.count("apply_candidate"), usize::from(!real));
        let prompted = rig.model.requests()[0].messages[0]
            .content
            .contains("curve optimizer values may only move toward");
        assert_eq!(prompted, real);
    }
}

#[test]
fn session_without_boost_fields_loads() {
    let session = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    let mut json = serde_json::to_value(&session).unwrap();
    let fields = json.as_object_mut().unwrap();
    for name in ["boost_best_mhz", "boost_plateau"] {
        assert!(fields.remove(name).is_some(), "{name}");
    }
    let loaded: Session = serde_json::from_value(json).unwrap();
    assert_eq!(loaded, session);
}

/// A session stored by an earlier version names a field that is gone.
#[test]
fn session_with_the_former_boost_field_loads() {
    let session = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    let mut json = serde_json::to_value(&session).unwrap();
    json["boost_measured_at"] = 25.into();
    let loaded: Session = serde_json::from_value(json).unwrap();
    assert_eq!(loaded, session);
}
