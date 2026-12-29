//! Who is blamed when a limit trial fails, what the brakes refuse, and what
//! a trial that waits for a missing knob goes through.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{
    AiError, BoxFuture, CompletionRequest, ConsultReason, Purpose, RejectReason, Rejected,
    TrialOutcome,
};
use aituner_brain::{
    BenchError, BenchRun, CancelToken, Clock, Command, ExecOutcome, Executor, ExecutorParts,
    HistoryStore, IdleGate, Interrupt, ManualClock, Observation, OwedStepBack, PaceSetting,
    PendingTrial, Session, SocketHwdClient, TestBench,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{EventKind, Goal, KnobChange, Rejection, Stage, TestMode, WaitReason};
use tokio::sync::watch;

use crate::executor::{START_MS, cores, good_model, until};
use crate::kept_gain::without_gain;
use crate::limit_blame::*;
use crate::support::{
    Cooling, CountingHwd, ExecHarness, FAN, FakeActivity, FakeAwake, REAL_BOOST, REAL_PPT,
    RealBench, RealHwd, RealHwdOptions, RunFault, ScriptedBench, SimHwd, SimHwdOptions,
    clean_observation, known_reference_of, real_co_id, restart_real_hwd, start_real_hwd,
    start_sim_hwd,
};

const GPU_PWR: &str = "gpu.power_limit_w";
const EN: aituner_ai::Lang = aituner_ai::Lang::En;

/// A model that proposes nothing.
fn waiting_model(req: &CompletionRequest) -> Result<String, AiError> {
    if req.purpose == Purpose::Decision {
        return Ok(decision_json(&[], &[], "wait"));
    }
    good_model(req)
}

/// Lets `d` of simulated time pass.
async fn pass_time(h: &ExecHarness, d: Duration) {
    let end = h.clock.now_unix_ms() + u64::try_from(d.as_millis()).unwrap();
    wait_for(|| h.clock.now_unix_ms() >= end).await;
}

#[track_caller]
fn wait_for(mut pred: impl FnMut() -> bool) -> impl Future<Output = ()> {
    let at = std::panic::Location::caller();
    async move {
        let met = async {
            while !pred() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let in_time = tokio::time::timeout(Duration::from_secs(10), met).await;
        assert!(in_time.is_ok(), "condition not met in time at {at}");
    }
}

fn change(knob: &str, value: i32) -> KnobChange {
    KnobChange {
        knob: id(knob),
        value,
    }
}

fn mce(at_unix_ms: u64, cpu: Option<u32>) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms,
        line: "mce".into(),
        cpu,
    }
}

/// A session with a plan over `knobs` that runs `pattern`, caught up with the
/// daemon's events.
async fn open_session(hwd: &RealHwd, mode: TestMode, knobs: &[&str], pattern: &str) -> Session {
    let mut s = Session::new(Goal::HighestPerformance, mode);
    s.plan = Some(plan_with(Goal::HighestPerformance, mode, knobs, pattern));
    s.last_event_seq = Some(hwd.hwd.lock().await.status().last_event_seq);
    s.last_check_ms = START_MS;
    s.last_look_ms = START_MS;
    s.last_consult_ms = START_MS;
    s.speed.reference = Some(known_reference_of(hwd).await);
    s
}

fn pending(changes: &[(&str, i32)], base: &[(&str, i32)]) -> PendingTrial {
    let session = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        0,
        &[],
        changes,
        base,
    );
    session.trial.unwrap()
}

const ALL_CORE: &str = r#"{"kind":"cpu_all_core_heavy","minutes":1}"#;
const LIGHT: &str = r#"{"kind":"cpu_single_core_light","core":0,"minutes":1}"#;

fn client(hwd: &RealHwd) -> Arc<CountingHwd> {
    Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))))
}

fn bench(hwd: &RealHwd, env: &RealEnv) -> RealBench {
    RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()))
}

fn applies(client: &CountingHwd) -> usize {
    client.count("apply_candidate")
}

// A knob that is missing for a while.

struct Waiting {
    env: RealEnv,
    hwd: RealHwd,
    client: Arc<CountingHwd>,
    bench: RealBench,
}

/// A CO trial, pending or deferred, whose knob the daemon does not offer.
async fn missing_co_scene(deferred: bool, phase_index: usize) -> Waiting {
    let env = RealEnv::new(EN, good_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    // Only in normal use is a trial put off, and there a value may only move
    // toward stability without a test load.
    keep_real_step(&hwd, &[(&co0, -5)]).await;
    let mode = if deferred {
        TestMode::NormalUse
    } else {
        TestMode::IdleOnly
    };
    let mut s = open_session(&hwd, mode, &[&co0], ALL_CORE).await;
    s.phase_index = phase_index;
    let trial = pending(&[(&co0, -3)], &[(&co0, -5)]);
    if deferred {
        s.deferred_trial = Some(trial);
    } else {
        s.trial = Some(trial);
    }
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    client.hide_co_knobs(true);
    let bench = bench(&hwd, &env);
    Waiting {
        env,
        hwd,
        client,
        bench,
    }
}

fn waits_for_co0(s: &aituner_schema::BrainStatus) -> bool {
    s.waiting == Some(WaitReason::KnobNotOffered) && s.missing_knobs == [real_co_id(0)]
}

fn waiting_trial(s: &Session) -> Option<Vec<KnobChange>> {
    let trial = s.trial.as_ref().or(s.deferred_trial.as_ref())?;
    Some(trial.changes.clone())
}

async fn keeps_the_trial_until_the_knob_returns(deferred: bool, phase_index: usize) {
    let w = missing_co_scene(deferred, phase_index).await;
    let mut h = w.env.spawn(w.client.clone(), w.bench.clone());
    if deferred {
        // What makes a trial that was put off due.
        h.send(Command::TestNow).await;
    }
    until(&mut h, waits_for_co0).await;
    let calls = w.client.count("knobs");
    let since = w.env.clock.now_unix_ms();
    pass_time(&h, Duration::from_secs(3600)).await;
    assert_eq!(w.env.consults().len(), 0);
    assert_eq!(applies(&w.client), 0);
    let s = w.env.session();
    assert_eq!(waiting_trial(&s), Some(vec![change(&co(0), -3)]));
    assert!(
        s.pending_rejections.is_empty(),
        "{:?}",
        s.pending_rejections
    );
    // A look now and then, not a loop without a wait.
    let looked = w.client.count("knobs") - calls;
    let waits = (w.env.clock.now_unix_ms() - since) / 10_000;
    assert!(
        u64::try_from(looked).unwrap() <= 3 * waits + 10,
        "{looked} looks over {waits} waits"
    );

    w.client.hide_co_knobs(false);
    wait_for(|| {
        w.env
            .trials()
            .iter()
            .any(|t| t.outcome == TrialOutcome::Passed)
    })
    .await;
    h.close().await;
    assert_eq!(real_lkg(&w.hwd, &co(0)).await, -3);
}

#[tokio::test]
async fn pending_trial_waits_for_its_missing_knob() {
    keeps_the_trial_until_the_knob_returns(false, 0).await;
}

#[tokio::test]
async fn deferred_trial_waits_for_its_missing_knob() {
    keeps_the_trial_until_the_knob_returns(true, 0).await;
}

#[tokio::test]
async fn trial_waiting_while_monitoring_names_its_missing_knob() {
    keeps_the_trial_until_the_knob_returns(true, 1).await;
}

#[tokio::test]
async fn kernel_error_ends_a_pending_trial_that_waits_for_a_knob() {
    let w = missing_co_scene(false, 0).await;
    let mut h = w.env.spawn(w.client.clone(), w.bench.clone());
    until(&mut h, waits_for_co0).await;
    w.bench
        .push_error(mce(w.env.clock.now_unix_ms() + 60_000, None));
    wait_for(|| w.env.consults().len() == 1).await;
    w.client.hide_co_knobs(false);
    pass_time(&h, Duration::from_secs(120)).await;
    h.close().await;
    // What waited is not applied over an error the model has not heard of.
    assert_eq!(applies(&w.client), 0);
    assert!(w.env.session().trial.is_none());
}

#[tokio::test]
async fn kernel_error_is_told_while_a_deferred_trial_waits_for_a_knob() {
    let w = missing_co_scene(true, 0).await;
    let mut h = w.env.spawn(w.client.clone(), w.bench.clone());
    h.send(Command::TestNow).await;
    until(&mut h, waits_for_co0).await;
    w.bench
        .push_error(mce(w.env.clock.now_unix_ms() + 60_000, None));
    wait_for(|| w.env.consults().len() == 1).await;
    pass_time(&h, Duration::from_secs(120)).await;
    h.close().await;
    assert_eq!(w.env.consults().len(), 1);
    assert_eq!(
        waiting_trial(&w.env.session()),
        Some(vec![change(&co(0), -3)])
    );
}

// The re-test of the kept values and a knob that is not offered.

/// An executor that cannot tell when the user is away: it never runs the
/// re-test, which would store the kept values itself.
fn spawn_without_gate(env: &RealEnv, client: Arc<CountingHwd>, bench: RealBench) -> ExecHarness {
    let (tx, _) = watch::channel(empty_status());
    let exec = Executor::new(ExecutorParts {
        hwd: client,
        providers: provider_source(env.provider.clone()),
        bench: Box::new(bench),
        store: env.store(),
        clock: env.clock.clone(),
        gate: None,
        cfg: cfg_for(EN),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(env.dir.path())),
        cpu_use: None,
    });
    crate::support::spawn_executor(exec, env.clock.clone())
}

/// Without an idle gate a limit trial is run only when the user asks.
async fn test_the_waiting_trial_now(env: &RealEnv, h: &ExecHarness) {
    wait_for(|| env.session().load_trial.is_some()).await;
    h.send(Command::TestNow).await;
}

/// A kept `-10` on core 0 and a monitoring session with a re-test due.
async fn recheck_scene(co_recheck: bool) -> (RealEnv, RealHwd, Session) {
    let env = RealEnv::new(EN, good_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.phase_index = 1;
    s.co_recheck = co_recheck;
    (env, hwd, s)
}

fn unclean() -> EventKind {
    EventKind::UncleanBootAtLkg {
        lkg_is_factory: false,
    }
}

fn crashed_at(env: &RealEnv, value: i32) -> bool {
    env.trials()
        .iter()
        .any(|t| t.knob == real_co_id(0) && t.value == value && t.outcome == TrialOutcome::Crashed)
}

#[tokio::test]
async fn crash_with_hidden_knobs_and_nothing_stored_keeps_the_retest_due() {
    let (env, hwd, s) = recheck_scene(true).await;
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    client.hide_co_knobs(true);
    client.inject_event(unclean());
    let bench = bench(&hwd, &env);
    let mut h = env.spawn(client.clone(), bench.clone());
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    pass_time(&h, Duration::from_secs(600)).await;
    assert!(env.session().co_recheck, "the re-test is still due");

    client.hide_co_knobs(false);
    wait_for(|| !env.session().co_recheck).await;
    h.close().await;
    assert!(!bench.runs().is_empty(), "the re-test ran");
}

/// The event that makes the re-test due stores what is kept, so that a crash
/// before the re-test is blamed whatever the next boot offers.
async fn stored_values_are_blamed_after(trigger: EventKind) {
    let (env, hwd, s) = recheck_scene(false).await;
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    client.inject_event(trigger);
    let bench = bench(&hwd, &env);
    let h = spawn_without_gate(&env, client, bench);
    wait_for(|| env.session().co_recheck).await;
    h.close().await;

    // The next boot: unclean, and without the CO knobs.
    let client = self::client(&hwd);
    client.hide_co_knobs(true);
    client.inject_event(unclean());
    let bench = self::bench(&hwd, &env);
    bench.set_boot("boot-1");
    let h = env.spawn(client, bench);
    wait_for(|| !env.session().co_recheck).await;
    h.close().await;
    assert!(crashed_at(&env, -10), "{:?}", env.trials());
    assert!(
        env.session()
            .owed_step_backs
            .iter()
            .any(|o| o.knob == real_co_id(0) && o.kept == -10)
    );
}

#[tokio::test]
async fn out_of_range_limit_stores_the_kept_values() {
    stored_values_are_blamed_after(EventKind::LkgOutOfRange {
        knob: id(REAL_PPT),
        lkg: 50,
    })
    .await;
}

#[tokio::test]
async fn snapped_limit_stores_the_kept_values() {
    stored_values_are_blamed_after(EventKind::LimitsSnappedToFactory {
        knobs: vec![id(REAL_PPT)],
    })
    .await;
}

#[tokio::test]
async fn limit_not_offered_stores_the_kept_values() {
    stored_values_are_blamed_after(EventKind::SavedValuesNotOffered {
        knobs: vec![id(REAL_PPT)],
    })
    .await;
}

#[tokio::test]
async fn promoted_limit_stores_the_kept_values() {
    stored_values_are_blamed_after(EventKind::CandidatePromoted {
        values: [(id(REAL_PPT), 90)].into(),
    })
    .await;
}

#[tokio::test]
async fn passed_limit_trial_stores_the_kept_values() {
    let (env, hwd, mut s) = recheck_scene(false).await;
    s.phase_index = 0;
    s.test_mode = TestMode::NormalUse;
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::NormalUse,
        &[REAL_PPT],
        ALL_CORE,
    ));
    s.trial = Some(pending(&[(REAL_PPT, 90)], &[(REAL_PPT, 1000)]));
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.never_slower();
    let h = spawn_without_gate(&env, client(&hwd), bench);
    test_the_waiting_trial_now(&env, &h).await;
    wait_for(|| env.session().co_recheck).await;
    h.close().await;
    assert_eq!(env.session().co_recheck_kept, vec![change(&co(0), -10)]);
}

#[tokio::test]
async fn passed_co_trial_updates_the_stored_values() {
    let (env, hwd, mut s) = recheck_scene(true).await;
    let co0 = co(0);
    s.co_recheck_kept = vec![change(&co0, -10)];
    s.phase_index = 0;
    s.test_mode = TestMode::NormalUse;
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::NormalUse,
        &[&co0],
        ALL_CORE,
    ));
    s.trial = Some(pending(&[(&co0, -8)], &[(&co0, -10)]));
    env.store().save_session(&s).unwrap();
    let h = spawn_without_gate(&env, client(&hwd), bench(&hwd, &env));
    wait_for(|| {
        env.trials()
            .iter()
            .any(|t| t.outcome == TrialOutcome::Passed)
    })
    .await;
    h.close().await;
    assert_eq!(env.session().co_recheck_kept, vec![change(&co0, -8)]);
}

#[tokio::test]
async fn value_stepped_back_is_what_a_later_crash_blames() {
    let (env, hwd, mut s) = recheck_scene(true).await;
    s.co_recheck_kept = vec![change(&co(0), -10)];
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.push_error(mce(START_MS + 1, Some(0)));
    let h = spawn_without_gate(&env, client(&hwd), bench);
    wait_for(|| env.session().owed_step_backs.is_empty() && !env.trials().is_empty()).await;
    pass_time(&h, Duration::from_secs(600)).await;
    let kept = real_lkg(&hwd, &co(0)).await;
    assert!(kept > -10);
    assert_eq!(env.session().co_recheck_kept, vec![change(&co(0), kept)]);
    h.close().await;
}

// A named core whose trial value failed while the kept one is further out.

async fn named_core_softened_in_the_trial(fault: RunFault) {
    let env = RealEnv::new(EN, good_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    keep_real_step(&hwd, &[(&co0, -5)]).await;
    keep_real_step(&hwd, &[(&co0, -10), (REAL_PPT, 90)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT, &co0], ALL_CORE).await;
    s.trial = Some(pending(
        &[(REAL_PPT, 1000), (&co0, -5)],
        &[(REAL_PPT, 90), (&co0, -10)],
    ));
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.fault_at(0, fault);
    let h = env.spawn(client(&hwd), bench);
    wait_for(|| !env.trials().is_empty() && env.session().owed_step_backs.is_empty()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    // -5 failed, so nothing at or near it stays on.
    assert_eq!(real_lkg(&hwd, &co0).await, -2);
}

#[tokio::test]
async fn core_named_by_a_machine_check_steps_back_from_its_trial_value() {
    named_core_softened_in_the_trial(RunFault::Kernel(mce(START_MS + 1000, Some(0)))).await;
}

#[tokio::test]
async fn core_named_by_a_mismatch_steps_back_from_its_trial_value() {
    named_core_softened_in_the_trial(RunFault::Mismatch {
        count: 1,
        cpus: vec![8],
    })
    .await;
}

// A limit change next to a boost raise is a limit trial.

async fn mixed_boost_scene(stopped: bool, kept_co: bool) -> (RealEnv, RealHwd, Session) {
    let env = RealEnv::new(EN, good_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    if kept_co {
        keep_real_step(&hwd, &[(&co(0), -5)]).await;
    }
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT, REAL_BOOST], LIGHT).await;
    s.limit_trials_stopped = stopped;
    (env, hwd, s)
}

fn mixed_trial() -> PendingTrial {
    pending(
        &[(REAL_PPT, 1000), (REAL_BOOST, 5575)],
        &[(REAL_PPT, 90), (REAL_BOOST, 5550)],
    )
}

fn refused_as_stopped(rejections: &[Rejected]) -> bool {
    rejections.iter().any(|r| {
        matches!(
            r,
            Rejected::Action {
                reason: RejectReason::LimitTrialsStopped,
                ..
            }
        )
    })
}

#[tokio::test]
async fn saved_trial_with_a_boost_raise_does_not_pass_the_stop() {
    let (env, hwd, mut s) = mixed_boost_scene(true, false).await;
    s.trial = Some(mixed_trial());
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    let h = env.spawn(client.clone(), bench(&hwd, &env));
    wait_for(|| env.session().trial.is_none()).await;
    h.close().await;
    assert_eq!(applies(&client), 0);
    // Still to be told, or told by a consultation made before the close.
    let pending = env.session().pending_rejections;
    let consulted = env.consults();
    assert!(
        refused_as_stopped(&pending) || consulted.iter().any(|c| refused_as_stopped(&c.rejections))
    );
}

#[tokio::test]
async fn decision_with_a_boost_raise_does_not_pass_the_stop() {
    let mut scene = mixed_boost_scene(true, false).await;
    let answer = |req: &CompletionRequest| -> Result<String, AiError> {
        if req.purpose == Purpose::Decision {
            return Ok(decision_json(
                &[(REAL_PPT, 1000), (REAL_BOOST, 5575)],
                &[],
                "both",
            ));
        }
        good_model(req)
    };
    let env = RealEnv::new(EN, answer);
    scene.2.pending_reasons = vec![ConsultReason::PhaseStart];
    env.store().save_session(&scene.2).unwrap();
    let hwd = scene.1;
    let bench = bench(&hwd, &env);
    let raised = Arc::new(AtomicBool::new(false));
    let (seen, cpu) = (raised.clone(), hwd.cpu.clone());
    bench.on_run(Box::new(move |_, _| {
        if cpu.value_of(REAL_PPT) != 90 {
            seen.store(true, Ordering::SeqCst);
        }
    }));
    let h = env.spawn(client(&hwd), bench);
    // Neither is tried: a raised boost would only go back.
    wait_for(|| {
        let consults = env.consults();
        let mut told = env.session().pending_rejections;
        told.extend(consults.into_iter().flat_map(|c| c.rejections));
        [REAL_PPT, REAL_BOOST].iter().all(|knob| {
            told.iter().any(|r| {
                matches!(r, Rejected::Action { knob: refused, reason: RejectReason::LimitTrialsStopped, .. }
                    if *refused == id(knob))
            })
        })
    })
    .await;
    h.close().await;
    assert!(!raised.load(Ordering::SeqCst));
    assert_eq!(real_lkg(&hwd, REAL_PPT).await, 90);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
    assert_eq!(env.trials(), []);
}

async fn mixed_crash(kept_co: bool) -> (RealEnv, RealHwd) {
    let (env, hwd, mut s) = mixed_boost_scene(false, kept_co).await;
    s.trial = Some(mixed_trial());
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(client(&hwd), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(client(&hwd), self::bench(&hwd, &env));
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    (env, hwd)
}

#[tokio::test]
async fn crash_of_a_mixed_boost_trial_blames_the_kept_values() {
    let (env, hwd) = mixed_crash(true).await;
    assert_eq!(real_lkg(&hwd, &co(0)).await, -2);
    assert_eq!(env.session().limit_crash_streak, 1);
}

#[tokio::test]
async fn crash_with_a_boost_above_factory_is_no_crash_at_factory() {
    let (env, _hwd) = mixed_crash(false).await;
    assert!(!env.session().limit_trials_stopped);
    assert!(env.trials().iter().any(|t| {
        t.knob == id(REAL_BOOST) && t.value == 5575 && t.outcome == TrialOutcome::Crashed
    }));
}

// Values of other modules in a limit trial that fails.

async fn fan_scene(cooling: &Cooling) -> (RealEnv, RealHwd) {
    let env = RealEnv::new(EN, good_model);
    let opts = RealHwdOptions {
        cooling: Some(cooling.clone()),
        ..RealHwdOptions::default()
    };
    let hwd = start_real_hwd(env.dir.path(), opts).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
    }
    (env, hwd)
}

async fn fan_trial(env: &RealEnv, hwd: &RealHwd, fan_from: i32, fan_to: i32) {
    let mut s = open_session(hwd, TestMode::IdleOnly, &[REAL_PPT, FAN], ALL_CORE).await;
    s.trial = Some(pending(
        &[(REAL_PPT, 1000), (FAN, fan_to)],
        &[(REAL_PPT, 90), (FAN, fan_from)],
    ));
    env.store().save_session(&s).unwrap();
}

fn recorded(env: &RealEnv, knob: &str, value: i32, outcome: TrialOutcome) -> bool {
    env.trials()
        .iter()
        .any(|t| t.knob == id(knob) && t.value == value && t.outcome == outcome)
}

async fn fan_crash(fan_to: i32) -> RealEnv {
    let cooling = Cooling::default();
    let (env, hwd) = fan_scene(&cooling).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    fan_trial(&env, &hwd, 150, fan_to).await;
    let bench = bench(&hwd, &env);
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(client(&hwd), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let opts = RealHwdOptions {
        cooling: Some(cooling),
        ..RealHwdOptions::default()
    };
    let hwd = restart_real_hwd(hwd, env.dir.path(), opts).await;
    let mut h = env.spawn(client(&hwd), self::bench(&hwd, &env));
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    env
}

#[tokio::test]
async fn crash_records_a_lowered_fan_value_and_does_not_stop_limit_trials() {
    let env = fan_crash(100).await;
    assert!(
        recorded(&env, FAN, 100, TrialOutcome::Crashed),
        "{:?}",
        env.trials()
    );
    assert!(!env.session().limit_trials_stopped);
}

#[tokio::test]
async fn crash_records_a_raised_fan_value_as_interrupted_and_stops() {
    let env = fan_crash(200).await;
    assert!(
        recorded(&env, FAN, 200, TrialOutcome::Interrupted),
        "{:?}",
        env.trials()
    );
    assert!(env.session().limit_trials_stopped);
}

/// A value that stays on the computer is blamed for nothing, so it must not
/// lift the only brake there is.
#[tokio::test]
async fn crash_with_a_fan_value_kept_off_factory_still_stops_limit_trials() {
    let cooling = Cooling::default();
    let (env, hwd) = fan_scene(&cooling).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90), (FAN, 100)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.trial = Some(pending(&[(REAL_PPT, 1000)], &[(REAL_PPT, 90)]));
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(client(&hwd), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let opts = RealHwdOptions {
        cooling: Some(cooling),
        ..RealHwdOptions::default()
    };
    let hwd = restart_real_hwd(hwd, env.dir.path(), opts).await;
    let mut h = env.spawn(client(&hwd), self::bench(&hwd, &env));
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    assert!(env.session().limit_trials_stopped);
}

#[tokio::test]
async fn named_core_mismatch_records_the_fan_value_too() {
    let cooling = Cooling::default();
    let (env, hwd) = fan_scene(&cooling).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    fan_trial(&env, &hwd, 150, 100).await;
    let bench = bench(&hwd, &env);
    bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: vec![0],
        },
    );
    let h = env.spawn(client(&hwd), bench);
    wait_for(|| env.session().trial.is_none()).await;
    h.close().await;
    assert!(
        recorded(&env, FAN, 100, TrialOutcome::ComputeMismatch),
        "{:?}",
        env.trials()
    );
}

#[tokio::test]
async fn failure_at_factory_is_told_as_more_than_a_crash() {
    for (lang, words) in [
        (EN, ["computed wrongly", "test load crashed"]),
        (aituner_ai::Lang::Tr, ["yanlış hesap", "test yükü çöktü"]),
    ] {
        let env = RealEnv::new(lang, good_model);
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
        let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
        s.trial = Some(pending(&[(REAL_PPT, 1000)], &[(REAL_PPT, 90)]));
        env.store().save_session(&s).unwrap();
        let bench = bench(&hwd, &env);
        bench.fault_at(
            0,
            RunFault::Mismatch {
                count: 1,
                cpus: Vec::new(),
            },
        );
        let mut h = env.spawn(client(&hwd), bench);
        let status = until(&mut h, |s| s.limit_trials_stopped).await;
        h.close().await;
        let told = status.last_explain.unwrap_or_default();
        for words in words {
            assert!(told.contains(words), "{told}");
        }
    }
}

// The brakes, at the decision and before the apply.

#[tokio::test]
async fn saved_trial_is_not_applied_while_limit_trials_are_stopped() {
    let env = RealEnv::new(EN, waiting_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.limit_trials_stopped = true;
    s.trial = Some(pending(&[(REAL_PPT, 1000)], &[(REAL_PPT, 90)]));
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    let h = env.spawn(client.clone(), bench(&hwd, &env));
    wait_for(|| env.session().trial.is_none()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    assert_eq!(applies(&client), 0);
    // A refusal by a brake asks no immediate repeat.
    let consults = env.consults();
    assert!(
        consults
            .iter()
            .all(|c| !c.reasons.contains(&ConsultReason::Rejected))
    );
    // Told at the next consultation, or still waiting for it.
    let told = consults.iter().any(|c| refused_as_stopped(&c.rejections));
    assert!(told || refused_as_stopped(&env.session().pending_rejections));
}

/// A refusal at the decision takes only the braked value out; refused before
/// the apply, the whole trial would be lost.
#[tokio::test]
async fn brake_at_the_decision_lets_the_rest_of_the_answer_be_tried() {
    let env = RealEnv::new(EN, |req| {
        if req.purpose == Purpose::Decision {
            return Ok(decision_json(
                &[(REAL_PPT, 1000), (&co(0), -5)],
                &[],
                "both",
            ));
        }
        good_model(req)
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    let co0 = co(0);
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT, &co0], ALL_CORE).await;
    s.limit_trials_stopped = true;
    s.pending_reasons = vec![ConsultReason::PhaseStart];
    env.store().save_session(&s).unwrap();
    let h = env.spawn(client(&hwd), bench(&hwd, &env));
    wait_for(|| {
        env.trials()
            .iter()
            .any(|t| t.knob == real_co_id(0) && t.outcome == TrialOutcome::Passed)
    })
    .await;
    h.close().await;
    assert_eq!(real_lkg(&hwd, REAL_PPT).await, 90);
}

// The GPU power brake.

async fn sim_gpu_scene(dir: &std::path::Path) -> (SimHwd, HistoryStore) {
    let hwd = start_sim_hwd(dir, SimHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
        for changes in [vec![change(GPU_PWR, 200)], vec![change(&co(0), -5)]] {
            core.apply_candidate(&changes, Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }
    }
    let store = HistoryStore::open(&dir.join("history.db")).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store.save_baseline(true, &[], START_MS).unwrap();
    (hwd, store)
}

/// Runs one saved trial of `changes` on the simulator until it is over, with
/// `errors` seen during its first run, and returns how often it was applied.
async fn sim_trial(
    dir: &std::path::Path,
    hwd: &SimHwd,
    store: &HistoryStore,
    changes: &[(&str, i32)],
    base: &[(&str, i32)],
    errors: Vec<KernelError>,
) -> (usize, Vec<Rejected>) {
    sim_trial_with(dir, hwd, store, changes, base, errors, |_| {}).await
}

/// [`sim_trial`] with the daemon's answers changed by `prepare`.
async fn sim_trial_with(
    dir: &std::path::Path,
    hwd: &SimHwd,
    store: &HistoryStore,
    changes: &[(&str, i32)],
    base: &[(&str, i32)],
    errors: Vec<KernelError>,
    prepare: fn(&CountingHwd),
) -> (usize, Vec<Rejected>) {
    let mut s = store.load_session().unwrap().unwrap_or_else(|| {
        let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
        s.plan = Some(plan_with(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            &[GPU_PWR],
            ALL_CORE,
        ));
        s
    });
    s.last_event_seq = Some(hwd.hwd.lock().await.status().last_event_seq);
    s.last_check_ms = START_MS;
    s.last_consult_ms = START_MS;
    s.pending_reasons.clear();
    s.trial = Some(pending(changes, base));
    store.save_session(&s).unwrap();
    let run = BenchRun {
        phase_id: "p1".into(),
        kind: aituner_schema::PatternKind::CpuAllCoreHeavy,
        cpu: None,
        period_ms: None,
        duration: Duration::from_secs(60),
        sampling: Duration::from_secs(1),
        metrics: Vec::new(),
        load: true,
    };
    let observation = aituner_brain::Observation {
        kernel_errors: errors,
        ..clean_observation(&run)
    };
    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    prepare(&client);
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
        Arc::new(FakeAwake::default()),
    );
    let (tx, _) = watch::channel(empty_status());
    let told = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = told.clone();
    let provider = Arc::new(FakeProvider::responder(move |req| {
        if req.purpose == Purpose::Decision {
            let context: aituner_ai::ConsultContext = embedded(req);
            seen.lock().unwrap().extend(context.rejections);
        }
        waiting_model(req)
    }));
    let exec = Executor::new(ExecutorParts {
        hwd: client.clone(),
        providers: provider_source(provider),
        bench: Box::new(ScriptedBench::new(vec![Ok(observation)])),
        store: HistoryStore::open(&dir.join("history.db")).unwrap(),
        clock: clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(EN),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir)),
        cpu_use: None,
    });
    let h = crate::support::spawn_executor(exec, clock);
    wait_for(|| {
        store
            .load_session()
            .unwrap()
            .is_some_and(|s| s.trial.is_none())
    })
    .await;
    h.close().await;
    let mut rejections = told.lock().unwrap().clone();
    rejections.extend(store.load_session().unwrap().unwrap().pending_rejections);
    (applies(&client), rejections)
}

#[tokio::test]
async fn gpu_brake_counts_raises_that_stop_short_of_factory() {
    let dir = tempfile::tempdir().unwrap();
    let (hwd, store) = sim_gpu_scene(dir.path()).await;
    for value in [270, 260] {
        let errors = vec![mce(START_MS + 1000, None)];
        sim_trial(
            dir.path(),
            &hwd,
            &store,
            &[(GPU_PWR, value)],
            &[(GPU_PWR, 200)],
            errors,
        )
        .await;
    }
    let s = store.load_session().unwrap().unwrap();
    assert_eq!(s.gpu_power_return_failures, 2);
    let (applied, _) = sim_trial(
        dir.path(),
        &hwd,
        &store,
        &[(GPU_PWR, 210)],
        &[(GPU_PWR, 200)],
        Vec::new(),
    )
    .await;
    assert_eq!(applied, 0, "every further raise is refused");
    // Lowering stays free.
    let (applied, _) = sim_trial(
        dir.path(),
        &hwd,
        &store,
        &[(GPU_PWR, 190)],
        &[(GPU_PWR, 200)],
        Vec::new(),
    )
    .await;
    assert_eq!(applied, 1);

    // A start by the user resets the brake.
    let clock = Arc::new(ManualClock::new(START_MS));
    let (tx, _) = watch::channel(empty_status());
    let exec = Executor::new(ExecutorParts {
        hwd: Arc::new(SocketHwdClient::new(&hwd.socket)),
        providers: provider_source(Arc::new(FakeProvider::responder(good_model))),
        bench: Box::new(ScriptedBench::new(Vec::new())),
        store: HistoryStore::open(&dir.path().join("history.db")).unwrap(),
        clock: clock.clone(),
        gate: None,
        cfg: cfg_for(EN),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir.path())),
        cpu_use: None,
    });
    let h = crate::support::spawn_executor(exec, clock);
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    wait_for(|| {
        store
            .load_session()
            .unwrap()
            .is_some_and(|s| s.gpu_power_return_failures == 0)
    })
    .await;
    h.close().await;
}

#[tokio::test]
async fn saved_gpu_raise_is_not_applied_while_the_brake_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let (hwd, store) = sim_gpu_scene(dir.path()).await;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[GPU_PWR],
        ALL_CORE,
    ));
    s.gpu_power_return_failures = 2;
    store.save_session(&s).unwrap();
    let (applied, rejections) = sim_trial(
        dir.path(),
        &hwd,
        &store,
        &[(GPU_PWR, 285)],
        &[(GPU_PWR, 200)],
        Vec::new(),
    )
    .await;
    assert_eq!(applied, 0);
    assert!(
        rejections.iter().any(|r| matches!(
            r,
            Rejected::Action {
                reason: RejectReason::GpuPowerLimitRaiseStopped,
                ..
            }
        )),
        "{rejections:?}"
    );
}

#[tokio::test]
async fn failed_gpu_clock_trial_still_blames_the_core_named() {
    let dir = tempfile::tempdir().unwrap();
    let (hwd, store) = sim_gpu_scene(dir.path()).await;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &["gpu.clock_offset_mhz"],
        ALL_CORE,
    ));
    store.save_session(&s).unwrap();
    sim_trial(
        dir.path(),
        &hwd,
        &store,
        &[("gpu.clock_offset_mhz", 15)],
        &[("gpu.clock_offset_mhz", 0)],
        vec![mce(START_MS + 1000, Some(0))],
    )
    .await;
    assert!(
        store
            .trials()
            .unwrap()
            .iter()
            .any(|t| t.knob == real_co_id(0) && t.value == -5 && t.outcome == TrialOutcome::Mce)
    );
}

// The core count of the processor layout, without CO knobs.

fn core_plan(core: u32) -> String {
    format!(
        r#"{{"schema":"aituner.plan/1","goal":"highest_performance","rationale":"r","phases":[{{"id":"p1","knobs":["cpu.ppt_w"],"strategy":"s","test":{{"mode":"idle_only","patterns":[{{"kind":"cpu_single_core_light","core":{core},"minutes":1}}]}},"sampling":{{"interval_s":1,"metrics":[]}},"watch_logs":["mce","nvidia_xid","compute_mismatch"],"success":"ok","consult":{{"after_minutes":5,"on":["phase_end","error_event"]}}}}]}}"#
    )
}

async fn hidden_co_scene(dir: &std::path::Path) -> RealHwd {
    let opts = RealHwdOptions {
        hide_co: true,
        ..RealHwdOptions::default()
    };
    let hwd = start_real_hwd(dir, opts).await;
    let mut core = hwd.hwd.lock().await;
    core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
        .unwrap();
    core.set_goal(Goal::HighestPerformance).unwrap();
    drop(core);
    hwd
}

#[tokio::test]
async fn new_plan_over_eight_cores_without_co_knobs_is_accepted() {
    let cores_told = Arc::new(std::sync::Mutex::new(Vec::new()));
    let told = cores_told.clone();
    let env = RealEnv::new(EN, move |req| {
        if req.purpose == Purpose::Plan {
            let context: serde_json::Value = embedded(req);
            told.lock().unwrap().push(context["cpu_cores"] == 8);
            return Ok(core_plan(7));
        }
        good_model(req)
    });
    let hwd = hidden_co_scene(env.dir.path()).await;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.last_event_seq = Some(hwd.hwd.lock().await.status().last_event_seq);
    s.last_check_ms = START_MS;
    env.store().save_session(&s).unwrap();
    let h = env.spawn(client(&hwd), bench(&hwd, &env));
    wait_for(|| env.session().plan.is_some()).await;
    h.close().await;
    assert_eq!(*cores_told.lock().unwrap(), [true]);
}

#[tokio::test]
async fn plan_revision_over_eight_cores_without_co_knobs_is_accepted() {
    let env = RealEnv::new(EN, |req| {
        if req.purpose == Purpose::Decision {
            return Ok(format!(
                r#"{{"schema":"aituner.decision/1","explain":"revise","actions":[],"mark_done":[],"plan_revision":{},"next_consult_minutes":5}}"#,
                core_plan(7)
            ));
        }
        good_model(req)
    });
    let hwd = hidden_co_scene(env.dir.path()).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.pending_reasons = vec![ConsultReason::PhaseStart];
    env.store().save_session(&s).unwrap();
    let h = env.spawn(client(&hwd), bench(&hwd, &env));
    wait_for(|| !env.consults().is_empty()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    let plan = env.session().plan.unwrap();
    assert_eq!(
        plan.phases[0].test.patterns[0].kind,
        aituner_schema::PatternKind::CpuSingleCoreLight
    );
}

// Smaller ones.

#[tokio::test]
async fn start_with_unreadable_knobs_still_drops_a_plan_with_a_missing_knob() {
    let env = RealEnv::new(EN, good_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[&co0], ALL_CORE).await;
    s.user_stopped = true;
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    client.hide_co_knobs(true);
    client.set_failing("knobs", true);
    let h = env.spawn(client.clone(), bench(&hwd, &env));
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    wait_for(|| !env.session().user_stopped).await;
    pass_time(&h, Duration::from_secs(60)).await;
    assert!(
        env.session().goal_pending,
        "the plan is still to be checked"
    );

    client.set_failing("knobs", false);
    wait_for(|| {
        env.session()
            .plan
            .is_none_or(|p| !p.phases[0].knobs.contains(&real_co_id(0)))
    })
    .await;
    h.close().await;
}

#[tokio::test]
async fn missing_knob_that_is_finished_does_not_hold_the_phase() {
    let env = RealEnv::new(EN, good_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[&co0, REAL_PPT], ALL_CORE).await;
    s.done_knobs = vec![real_co_id(0)].into_iter().collect();
    s.pending_reasons = vec![ConsultReason::Scheduled];
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    client.hide_co_knobs(true);
    let h = env.spawn(client, bench(&hwd, &env));
    wait_for(|| !env.consults().is_empty()).await;
    h.close().await;
}

#[tokio::test]
async fn out_of_range_power_limit_keeps_the_boost_gain() {
    let env = RealEnv::new(EN, good_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.boost_best_mhz = Some(5400);
    s.boost_plateau = true;
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    client.inject_event(EventKind::LkgOutOfRange {
        knob: id(REAL_PPT),
        lkg: 50,
    });
    let h = env.spawn(client, bench(&hwd, &env));
    wait_for(|| env.session().co_recheck || !env.consults().is_empty()).await;
    h.close().await;
    let s = env.session();
    assert_eq!(s.boost_best_mhz, Some(5400));
    assert!(s.boost_plateau);
}

#[tokio::test]
async fn knob_that_goes_away_during_the_idle_wait_keeps_the_trial() {
    let w = missing_co_scene(false, 0).await;
    w.client.hide_co_knobs(false);
    let activity = Arc::new(FakeActivity::new(Activity::Active));
    let gate = IdleGate::new(activity.clone(), Arc::new(FakeAwake::default()));
    let (tx, _) = watch::channel(empty_status());
    let exec = Executor::new(ExecutorParts {
        hwd: w.client.clone(),
        providers: provider_source(w.env.provider.clone()),
        bench: Box::new(w.bench.clone()),
        store: w.env.store(),
        clock: w.env.clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(EN),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(w.env.dir.path())),
        cpu_use: None,
    });
    let mut h = crate::support::spawn_executor(exec, w.env.clock.clone());
    until(&mut h, |s| s.waiting == Some(WaitReason::NotIdle)).await;
    w.client.hide_co_knobs(true);
    activity.set(Activity::Idle { since_unix_ms: 1 });
    until(&mut h, waits_for_co0).await;
    h.close().await;
    assert_eq!(applies(&w.client), 0);
    assert_eq!(
        waiting_trial(&w.env.session()),
        Some(vec![change(&co(0), -3)])
    );
}

/// A fan raised part of the way back to factory is off factory but not barred:
/// lifting the stop for it would let the same crash come again and again.
#[tokio::test]
async fn crash_with_a_fan_value_raised_part_of_the_way_stops_limit_trials() {
    let cooling = Cooling::default();
    let (env, hwd) = fan_scene(&cooling).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90), (FAN, 100)]).await;
    fan_trial(&env, &hwd, 100, 120).await;
    let bench = bench(&hwd, &env);
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(client(&hwd), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let opts = RealHwdOptions {
        cooling: Some(cooling),
        ..RealHwdOptions::default()
    };
    let hwd = restart_real_hwd(hwd, env.dir.path(), opts).await;
    let mut h = env.spawn(client(&hwd), self::bench(&hwd, &env));
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    assert!(
        recorded(&env, FAN, 120, TrialOutcome::Interrupted),
        "{:?}",
        env.trials()
    );
    assert!(env.session().limit_trials_stopped);
}

// An answer that proposes only what is already kept.

async fn consults_over_a_day(model: fn(&CompletionRequest) -> Result<String, AiError>) -> usize {
    let env = RealEnv::new(EN, model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    keep_real_step(&hwd, &[(&co0, -5)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[&co0], ALL_CORE).await;
    s.pending_reasons = vec![ConsultReason::PhaseStart];
    env.store().save_session(&s).unwrap();
    let h = env.spawn(client(&hwd), bench(&hwd, &env));
    let end = START_MS + 24 * 3_600_000;
    let day = async {
        while env.clock.now_unix_ms() < end {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    let consults = env.consults.clone();
    tokio::time::timeout(Duration::from_secs(120), day)
        .await
        .expect("a day passes");
    let count = consults.lock().unwrap().len();
    h.close().await;
    count
}

fn kept_value_model(req: &CompletionRequest) -> Result<String, AiError> {
    if req.purpose == Purpose::Decision {
        return Ok(decision_json(&[(&co(0), -5)], &[], "again"));
    }
    good_model(req)
}

#[tokio::test]
async fn a_model_that_proposes_the_kept_value_is_asked_at_the_usual_pace() {
    let usual = consults_over_a_day(waiting_model).await;
    let kept = consults_over_a_day(kept_value_model).await;
    // Simulated time may be a little past the day when it is read.
    assert!(kept <= usual + 1, "{kept} consultations, usually {usual}");
}

// A deferred trial of a knob that is not offered holds up nothing else.

/// Normal use with core 0 kept at -10 and a deferred trial of a fan this
/// computer does not offer.
async fn deferred_fan_scene(phase_index: usize, deferred: bool) -> (RealEnv, RealHwd, Session) {
    let env = RealEnv::new(EN, waiting_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10)]).await;
    let mut s = open_session(&hwd, TestMode::NormalUse, &[REAL_PPT], ALL_CORE).await;
    s.phase_index = phase_index;
    if deferred {
        s.deferred_trial = Some(pending(&[(FAN, 100)], &[(FAN, 150)]));
    }
    (env, hwd, s)
}

#[tokio::test]
async fn the_retest_runs_while_a_deferred_trial_misses_its_knob() {
    let (env, hwd, mut s) = deferred_fan_scene(1, true).await;
    s.co_recheck = true;
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    let runs = bench.clone();
    let mut h = env.spawn(client(&hwd), bench);
    wait_for(|| !env.session().co_recheck).await;
    let status = until(&mut h, |s| !s.missing_knobs.is_empty()).await;
    h.close().await;
    assert!(!runs.runs().is_empty());
    assert_eq!(status.missing_knobs, [id(FAN)]);
    assert_eq!(
        env.session().deferred_trial.map(|t| t.changes),
        Some(vec![change(FAN, 100)])
    );
}

async fn consults_in_six_hours(deferred: bool) -> usize {
    let (env, hwd, s) = deferred_fan_scene(0, deferred).await;
    env.store().save_session(&s).unwrap();
    let h = env.spawn(client(&hwd), bench(&hwd, &env));
    pass_time(&h, Duration::from_secs(6 * 3600)).await;
    let count = env.consults().len();
    h.close().await;
    assert_eq!(env.session().deferred_trial.is_some(), deferred);
    count
}

#[tokio::test]
async fn an_open_phase_goes_on_while_a_deferred_trial_misses_its_knob() {
    let without = consults_in_six_hours(false).await;
    let with = consults_in_six_hours(true).await;
    assert!(without > 0);
    assert!(
        with.abs_diff(without) <= 1,
        "{with} with it, {without} without"
    );
}

// The GPU power brake and a lowering that passes.

#[tokio::test]
async fn a_passed_lowering_does_not_reset_the_gpu_brake() {
    let dir = tempfile::tempdir().unwrap();
    let (hwd, store) = sim_gpu_scene(dir.path()).await;
    let trial = async |value: i32, base: i32, fails: bool| {
        let errors = if fails {
            vec![mce(START_MS + 1000, None)]
        } else {
            Vec::new()
        };
        sim_trial(
            dir.path(),
            &hwd,
            &store,
            &[(GPU_PWR, value)],
            &[(GPU_PWR, base)],
            errors,
        )
        .await
        .0
    };
    assert_eq!(trial(285, 200, true).await, 1);
    assert_eq!(trial(199, 200, false).await, 1);
    assert_eq!(trial(285, 199, true).await, 1);
    assert_eq!(trial(198, 199, false).await, 1);
    assert_eq!(trial(285, 198, true).await, 0, "the third raise is refused");
}

// A named core that failed with its trial value at factory.

async fn named_core_at_factory_in_the_trial(fault: RunFault) {
    let env = RealEnv::new(EN, waiting_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    keep_real_step(&hwd, &[(&co0, -5)]).await;
    keep_real_step(&hwd, &[(&co0, -10), (REAL_PPT, 90)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT, &co0], ALL_CORE).await;
    s.trial = Some(pending(
        &[(REAL_PPT, 1000), (&co0, 0)],
        &[(REAL_PPT, 90), (&co0, -10)],
    ));
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.fault_at(0, fault);
    let h = env.spawn(client(&hwd), bench);
    wait_for(|| !env.trials().is_empty() && env.session().owed_step_backs.is_empty()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    // A margin's worth back from the kept value.
    assert_eq!(real_lkg(&hwd, &co0).await, -7);
    assert!(!env.session().limit_trials_stopped);
    // Factory itself is not barred.
    assert!(
        env.trials()
            .iter()
            .all(|t| t.knob != id(&co0) || t.value != 0 || t.outcome == TrialOutcome::Interrupted),
        "{:?}",
        env.trials()
    );
}

#[tokio::test]
async fn a_core_at_factory_named_by_a_machine_check_leaves_its_kept_value() {
    named_core_at_factory_in_the_trial(RunFault::Kernel(mce(START_MS + 1000, Some(0)))).await;
}

#[tokio::test]
async fn a_core_at_factory_named_by_a_mismatch_leaves_its_kept_value() {
    named_core_at_factory_in_the_trial(RunFault::Mismatch {
        count: 1,
        cpus: vec![8],
    })
    .await;
}

// Guards of the wait for a missing knob.

#[tokio::test]
async fn knob_that_goes_away_just_before_the_apply_keeps_the_trial() {
    let env = RealEnv::new(EN, waiting_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    keep_real_step(&hwd, &[(&co0, -5)]).await;
    // A step toward stability in normal use is applied without a wait for
    // the user.
    let mut s = open_session(&hwd, TestMode::NormalUse, &[&co0], ALL_CORE).await;
    s.trial = Some(pending(&[(&co0, -3)], &[(&co0, -5)]));
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    let weak = Arc::downgrade(&client);
    client.on_call(
        "status",
        Box::new(move || {
            // The status asked for after the knobs were read the first time
            // is the one right before the apply.
            if let Some(client) = weak.upgrade()
                && client.count("knobs") > 0
            {
                client.hide_co_knobs(true);
            }
        }),
    );
    let mut h = env.spawn(client.clone(), bench(&hwd, &env));
    until(&mut h, waits_for_co0).await;
    h.close().await;
    assert_eq!(applies(&client), 0);
    assert!(env.session().pending_rejections.is_empty());
    assert_eq!(
        waiting_trial(&env.session()),
        Some(vec![change(&co(0), -3)])
    );
}

#[tokio::test]
async fn the_simulator_does_not_wait_for_a_missing_knob() {
    let dir = tempfile::tempdir().unwrap();
    let (hwd, store) = sim_gpu_scene(dir.path()).await;
    let (applied, _) = sim_trial_with(
        dir.path(),
        &hwd,
        &store,
        &[(&co(0), -3)],
        &[(&co(0), -5)],
        Vec::new(),
        |client| client.hide_co_knobs(true),
    )
    .await;
    // The trial is over, however the daemon takes it.
    assert!(applied <= 1);
}

// A hardware error while a pending trial waits.

/// A bench whose kernel log cannot be read again once it has told of an
/// error.
struct OnceBench {
    inner: RealBench,
    told: bool,
}

impl TestBench for OnceBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        self.inner.run(run, cancel)
    }

    fn errors_since<'a>(
        &'a mut self,
        since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async move {
            if self.told {
                return Err(BenchError::ZeroSampling);
            }
            let found = self.inner.errors_since(since_unix_ms).await?;
            self.told = !found.is_empty();
            Ok(found)
        })
    }

    fn boot_id(&self) -> Option<String> {
        self.inner.boot_id()
    }
}

#[tokio::test]
async fn an_error_read_while_a_trial_waits_is_taken_up_without_a_second_read() {
    let w = missing_co_scene(false, 0).await;
    // Core 1 is offered and kept off factory: the error names it.
    keep_real_step(&w.hwd, &[(&co(1), -5)]).await;
    w.client.hide_co_knobs(false);
    w.client.hide_knob(&co(0));
    let (tx, _) = watch::channel(empty_status());
    let exec = Executor::new(ExecutorParts {
        hwd: w.client.clone(),
        providers: provider_source(w.env.provider.clone()),
        bench: Box::new(OnceBench {
            inner: w.bench.clone(),
            told: false,
        }),
        store: w.env.store(),
        clock: w.env.clock.clone(),
        gate: Some(IdleGate::new(
            Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
            Arc::new(FakeAwake::default()),
        )),
        cfg: cfg_for(EN),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(w.env.dir.path())),
        cpu_use: None,
    });
    let mut h = crate::support::spawn_executor(exec, w.env.clock.clone());
    until(&mut h, |s| s.waiting == Some(WaitReason::KnobNotOffered)).await;
    w.bench
        .push_error(mce(w.env.clock.now_unix_ms() + 60_000, Some(1)));
    wait_for(|| w.env.session().trial.is_none()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    assert!(
        w.env
            .trials()
            .iter()
            .any(|t| t.knob == real_co_id(1) && t.outcome == TrialOutcome::Mce),
        "{:?}",
        w.env.trials()
    );
}

/// The stop has two causes and, after a restart, only the flag is known.
#[tokio::test]
async fn the_stop_is_told_with_both_of_its_causes() {
    for (lang, repeated, factory) in [
        (EN, "repeated failures", "CPU's factory voltage settings"),
        (
            aituner_ai::Lang::Tr,
            "birkaç kez",
            "işlemcinin fabrika gerilim ayarlarında",
        ),
    ] {
        let env = RealEnv::new(lang, waiting_model);
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
        s.limit_trials_stopped = true;
        env.store().save_session(&s).unwrap();
        let mut h = env.spawn(client(&hwd), bench(&hwd, &env));
        let status = until(&mut h, |s| s.limit_trials_stopped).await;
        h.close().await;
        let told = status.last_explain.unwrap_or_default();
        assert!(told.contains(repeated) && told.contains(factory), "{told}");
    }
}

// The count of failed limit trials.

#[tokio::test]
async fn the_third_failure_still_steps_the_kept_value_back() {
    let env = RealEnv::new(EN, waiting_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    keep_real_step(&hwd, &[(&co0, -5)]).await;
    keep_real_step(&hwd, &[(&co0, -10), (REAL_PPT, 90)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.limit_failures = 2;
    s.trial = Some(pending(&[(REAL_PPT, 1000)], &[(REAL_PPT, 90)]));
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        },
    );
    let h = env.spawn(client(&hwd), bench);
    wait_for(|| !env.trials().is_empty() && env.session().owed_step_backs.is_empty()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    assert!(env.session().limit_trials_stopped);
    assert_eq!(real_lkg(&hwd, &co0).await, -7);
}

#[tokio::test]
async fn a_start_sets_the_count_of_failures_back() {
    let env = RealEnv::new(EN, waiting_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.limit_failures = 3;
    s.limit_trials_stopped = true;
    env.store().save_session(&s).unwrap();
    let h = env.spawn(client(&hwd), bench(&hwd, &env));
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    wait_for(|| env.session().limit_failures == 0).await;
    h.close().await;
    assert!(!env.session().limit_trials_stopped);
}

/// Asked to test now while the model cannot be asked, a trial that misses a
/// knob still waits, and not in a loop without a wait.
#[tokio::test]
async fn test_now_does_not_start_a_deferred_trial_that_misses_its_knob() {
    let env = RealEnv::new(EN, |req| {
        if req.purpose == Purpose::Decision {
            return Err(AiError::Auth);
        }
        good_model(req)
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let mut s = open_session(&hwd, TestMode::NormalUse, &[REAL_PPT], ALL_CORE).await;
    s.pending_reasons = vec![ConsultReason::PhaseStart];
    s.deferred_trial = Some(pending(&[(FAN, 100)], &[(FAN, 150)]));
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    let h = env.spawn(client.clone(), bench(&hwd, &env));
    wait_for(|| env.consults().len() == 1).await;
    h.send(Command::TestNow).await;
    let calls = client.count("knobs");
    let since = env.clock.now_unix_ms();
    pass_time(&h, Duration::from_secs(3600)).await;
    let looked = client.count("knobs") - calls;
    let waits = (env.clock.now_unix_ms() - since) / 10_000;
    h.close().await;
    assert!(
        u64::try_from(looked).unwrap() <= 3 * waits + 10,
        "{looked} looks over {waits} waits"
    );
    assert!(env.session().deferred_trial.is_some());
    assert_eq!(applies(&client), 0);
}

// A kept value named for a knob of the deferred trial.

/// PPT kept at 90, a trial of 100 put off, and a consultation after an error
/// that is answered with `actions`.
async fn deferred_ppt_answered_with(actions: fn() -> Vec<(String, i32)>) -> (usize, Session) {
    let env = RealEnv::new(EN, move |req| {
        if req.purpose == Purpose::Decision {
            let actions = actions();
            let actions: Vec<(&str, i32)> = actions.iter().map(|(k, v)| (k.as_str(), *v)).collect();
            return Ok(decision_json(&actions, &[], "stay"));
        }
        good_model(req)
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let co0 = co(0);
    let mut s = open_session(&hwd, TestMode::NormalUse, &[REAL_PPT, &co0], ALL_CORE).await;
    s.pending_reasons = vec![ConsultReason::ErrorEvent];
    s.deferred_trial = Some(pending(&[(REAL_PPT, 100)], &[(REAL_PPT, 90)]));
    env.store().save_session(&s).unwrap();
    let client = client(&hwd);
    let h = env.spawn(client.clone(), bench(&hwd, &env));
    wait_for(|| !env.consults().is_empty()).await;
    pass_time(&h, Duration::from_secs(6 * 3600)).await;
    h.close().await;
    (applies(&client), env.session())
}

#[tokio::test]
async fn naming_the_kept_value_takes_the_deferred_trial_back() {
    let (applied, s) = deferred_ppt_answered_with(|| vec![(REAL_PPT.into(), 90)]).await;
    assert_eq!(applied, 0);
    assert_eq!(s.deferred_trial, None);
}

#[tokio::test]
async fn a_kept_value_of_another_knob_leaves_the_deferred_trial() {
    let (applied, _) = deferred_ppt_answered_with(|| vec![(co(0), 0)]).await;
    assert!(applied > 0, "the trial that was put off is tried");
}

// A knob that returns, or goes, between two reads of one step.

/// The deferred CO scene with a consultation long overdue; the knob is hidden
/// for the knob reads `hidden` says, counted from 1.
async fn flickering_knob(hidden: fn(usize) -> bool) -> (Waiting, ExecHarness) {
    let w = missing_co_scene(true, 0).await;
    let mut s = w.env.session();
    s.last_consult_ms = 0;
    s.last_look_ms = 0;
    w.env.store().save_session(&s).unwrap();
    w.client.hide_co_knobs(hidden(1));
    let weak = Arc::downgrade(&w.client);
    w.client.on_call(
        "knobs",
        Box::new(move || {
            if let Some(client) = weak.upgrade() {
                client.hide_co_knobs(hidden(client.count("knobs")));
            }
        }),
    );
    let h = w.env.spawn(w.client.clone(), w.bench.clone());
    (w, h)
}

#[tokio::test]
async fn a_knob_back_within_one_step_is_not_overtaken_by_a_consultation() {
    let (w, h) = flickering_knob(|read| read == 1).await;
    wait_for(|| {
        !w.env.consults().is_empty()
            || w.env
                .trials()
                .iter()
                .any(|t| t.outcome == TrialOutcome::Passed)
    })
    .await;
    h.close().await;
    assert_eq!(real_lkg(&w.hwd, &co(0)).await, -3);
}

#[tokio::test]
async fn a_knob_gone_within_one_step_keeps_the_deferred_trial() {
    let (w, mut h) = flickering_knob(|read| read > 1).await;
    until(&mut h, waits_for_co0).await;
    h.close().await;
    assert_eq!(applies(&w.client), 0);
    assert_eq!(
        waiting_trial(&w.env.session()),
        Some(vec![change(&co(0), -3)])
    );
}

// A core that fails at factory in a trial, close to factory.

#[tokio::test]
async fn a_core_that_failed_at_factory_near_factory_ends_at_an_allowed_value() {
    let env = RealEnv::new(EN, |req| {
        if req.purpose == Purpose::Decision {
            return Ok(decision_json(&[(&co(0), 0)], &[], "factory"));
        }
        good_model(req)
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let co0 = co(0);
    keep_real_step(&hwd, &[(&co0, -2), (REAL_PPT, 90)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT, &co0], ALL_CORE).await;
    s.trial = Some(pending(
        &[(REAL_PPT, 1000), (&co0, 0)],
        &[(REAL_PPT, 90), (&co0, -2)],
    ));
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.fault_at(0, RunFault::Kernel(mce(START_MS + 1000, Some(0))));
    let h = env.spawn(client(&hwd), bench);
    let refused = || {
        env.consults()
            .iter()
            .flat_map(|c| c.rejections.clone())
            .any(|r| {
                matches!(
                    r,
                    Rejected::Action {
                        value: 0,
                        reason: RejectReason::Limit {
                            rejection: Rejection::MarginTooSmall { .. }
                        },
                        ..
                    }
                )
            })
    };
    wait_for(refused).await;
    h.close().await;
    assert_eq!(real_lkg(&hwd, &co0).await, 1);
}

// A kept core that is not offered while the kept values are tested.

/// Cores 0 and 1 kept at -5 with their re-test due; core 0 is hidden.
async fn absent_core_scene() -> (RealEnv, RealHwd) {
    let env = RealEnv::new(EN, waiting_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (&co(1), -5)]).await;
    let mut s = open_session(&hwd, TestMode::IdleOnly, &[REAL_PPT], ALL_CORE).await;
    s.phase_index = 1;
    s.co_recheck = true;
    s.co_recheck_kept = vec![change(&co(0), -5), change(&co(1), -5)];
    env.store().save_session(&s).unwrap();
    (env, hwd)
}

fn without_core_0(hwd: &RealHwd) -> Arc<CountingHwd> {
    let client = client(hwd);
    client.hide_knob(&co(0));
    client
}

/// The logical CPUs the single-core runs of `bench` were on.
fn tested_cpus(bench: &RealBench) -> Vec<u32> {
    let runs = without_gain(&bench.runs());
    runs.iter().filter_map(|run| run.cpu).collect()
}

#[tokio::test]
async fn a_core_that_is_not_offered_stays_due_for_its_retest() {
    let (env, hwd) = absent_core_scene().await;
    let first = bench(&hwd, &env);
    let h = env.spawn(without_core_0(&hwd), first.clone());
    wait_for(|| first.runs().len() == 2).await;
    pass_time(&h, Duration::from_secs(3600)).await;
    h.close().await;
    assert_eq!(tested_cpus(&first), [1]);
    assert_eq!(first.runs().len(), 2, "nothing runs again while it is away");
    assert!(env.session().co_recheck);
    assert_eq!(env.session().co_recheck_kept, [change(&co(0), -5)]);
    assert!(env.consults().len() <= 2, "{}", env.consults().len());

    // A clean restart changes nothing of it.
    let second = bench(&hwd, &env);
    let h = env.spawn(without_core_0(&hwd), second.clone());
    pass_time(&h, Duration::from_secs(3600)).await;
    h.close().await;
    assert!(second.runs().is_empty());

    let third = bench(&hwd, &env);
    let h = env.spawn(client(&hwd), third.clone());
    wait_for(|| !env.session().co_recheck).await;
    h.close().await;
    assert_eq!(tested_cpus(&third), [0], "only what was not tested");
    assert!(env.session().co_recheck_kept.is_empty());
}

#[tokio::test]
async fn a_retest_that_is_cut_keeps_the_absent_core_and_the_others_due() {
    let (env, hwd) = absent_core_scene().await;
    let first = bench(&hwd, &env);
    first.fault_at(0, RunFault::Cut(Interrupt::UserReturned));
    let h = env.spawn(without_core_0(&hwd), first.clone());
    wait_for(|| first.runs().len() == 3 && !env.session().co_recheck_running).await;
    h.close().await;
    // The cut run is made again, then the core that stayed away is due.
    assert_eq!(tested_cpus(&first), [1, 1]);
    assert_eq!(env.session().co_recheck_kept, [change(&co(0), -5)]);
}

#[tokio::test]
async fn a_crash_during_a_retest_keeps_the_absent_core_due() {
    let (env, hwd) = absent_core_scene().await;
    let first = bench(&hwd, &env);
    first.fault_at(0, RunFault::Crash);
    let h = env.spawn(without_core_0(&hwd), first);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let second = bench(&hwd, &env);
    second.set_boot("boot-1");
    let h = env.spawn(without_core_0(&hwd), second);
    wait_for(|| !env.session().co_recheck_running).await;
    pass_time(&h, Duration::from_secs(600)).await;
    h.close().await;
    assert!(env.session().co_recheck);
    assert_eq!(env.session().co_recheck_kept, [change(&co(0), -5)]);
}

#[tokio::test]
async fn a_crash_while_only_the_absent_core_is_due_blames_everything_kept() {
    let (env, hwd) = absent_core_scene().await;
    let mut s = env.session();
    s.co_recheck_done = vec![id(&co(1))];
    s.co_recheck_kept = vec![change(&co(0), -5)];
    env.store().save_session(&s).unwrap();
    let client = without_core_0(&hwd);
    client.inject_event(unclean());
    let h = env.spawn(client, bench(&hwd, &env));
    wait_for(|| !env.session().co_recheck).await;
    h.close().await;
    let crashed: Vec<_> = env
        .trials()
        .into_iter()
        .filter(|t| t.outcome == TrialOutcome::Crashed)
        .map(|t| t.knob)
        .collect();
    // Core 1 passed its test, but it was on in the crash as well.
    assert_eq!(crashed, [id(&co(0)), id(&co(1))]);
}

/// The scene in which only the absent core 0 is still due.
async fn only_core_0_due() -> (RealEnv, RealHwd, Session) {
    let (env, hwd) = absent_core_scene().await;
    let mut s = env.session();
    s.co_recheck_done = vec![id(&co(1))];
    s.co_recheck_kept = vec![change(&co(0), -5)];
    (env, hwd, s)
}

#[tokio::test]
async fn a_limit_changed_by_the_daemon_makes_every_core_due_again() {
    let (env, hwd, s) = only_core_0_due().await;
    env.store().save_session(&s).unwrap();
    let client = without_core_0(&hwd);
    client.inject_event(EventKind::LimitsSnappedToFactory {
        knobs: vec![id(REAL_PPT)],
    });
    let bench = bench(&hwd, &env);
    let h = env.spawn(client, bench.clone());
    wait_for(|| tested_cpus(&bench) == [1]).await;
    h.close().await;
}

#[tokio::test]
async fn a_passed_limit_trial_makes_every_core_due_again() {
    let (env, hwd, mut s) = only_core_0_due().await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    s.last_event_seq = Some(hwd.hwd.lock().await.status().last_event_seq);
    s.test_mode = TestMode::NormalUse;
    // A lowering: a raise would test every core on its way.
    s.trial = Some(pending(&[(REAL_PPT, 80)], &[(REAL_PPT, 90)]));
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    bench.never_slower();
    // Every core is offered (an apply is refused while the brain sees fewer
    // knobs than the daemon has), and without an idle gate the test of the
    // kept values waits, so what became due can be read.
    let h = spawn_without_gate(&env, client(&hwd), bench);
    test_the_waiting_trial_now(&env, &h).await;
    wait_for(|| {
        env.trials()
            .iter()
            .any(|t| t.outcome == TrialOutcome::Passed)
            && env.session().trial.is_none()
    })
    .await;
    h.close().await;
    assert!(env.session().co_recheck);
    assert!(env.session().co_recheck_done.is_empty());
}

// A step back owed for a core that is not offered.

#[tokio::test]
async fn a_step_back_of_an_absent_core_does_not_hold_up_the_retest() {
    let (env, hwd) = absent_core_scene().await;
    let first = bench(&hwd, &env);
    let h = env.spawn(without_core_0(&hwd), first.clone());
    wait_for(|| first.runs().len() == 2 && !env.session().co_recheck_running).await;
    h.close().await;

    let owed_core_0 = || {
        let owed = env.session().owed_step_backs;
        // That of core 1 is owed too: it was on in the crash.
        owed.iter().any(|o| o.knob == id(&co(0)))
    };
    // An unclean boot blames the stored value of the absent core.
    let second = without_core_0(&hwd);
    second.inject_event(unclean());
    let crashed = bench(&hwd, &env);
    crashed.set_boot("boot-1");
    let h = env.spawn(second, crashed);
    wait_for(owed_core_0).await;
    h.close().await;

    // The step back of core 1 cannot be taken here: this daemon has more
    // knobs than its client shows, so it refuses every apply.
    let mut session = env.session();
    session.owed_step_backs.retain(|o| o.knob == id(&co(0)));
    env.store().save_session(&session).unwrap();
    // The limit changes again: core 1 is tested under it.
    let again = without_core_0(&hwd);
    again.inject_event(EventKind::LimitsSnappedToFactory {
        knobs: vec![id(REAL_PPT)],
    });
    let third = bench(&hwd, &env);
    let h = env.spawn(again, third.clone());
    wait_for(|| third.runs().len() == 2 && !env.session().co_recheck_running).await;
    pass_time(&h, Duration::from_secs(3600)).await;
    h.close().await;
    assert_eq!(tested_cpus(&third), [1]);
    assert_eq!(third.runs().len(), 2, "nothing runs again while it is away");
    assert!(owed_core_0());

    let h = env.spawn(client(&hwd), bench(&hwd, &env));
    wait_for(|| env.session().owed_step_backs.is_empty() && !env.session().co_recheck).await;
    h.close().await;
    assert_eq!(real_lkg(&hwd, &co(0)).await, -4);
}

// A limit that changes while the kept values are tested.

#[derive(Clone, Copy)]
enum Change {
    ByTheDaemon,
    ByHand,
}

/// Changes a limit in the middle of the run `at` of `bench`.
fn limit_changes_in_run(
    bench: &RealBench,
    at: usize,
    how: Change,
    hwd: &RealHwd,
    client: &Arc<CountingHwd>,
) {
    let shared = hwd.hwd.clone();
    let client = client.clone();
    bench.on_run(Box::new(move |index, _| {
        if index != at {
            return;
        }
        match how {
            Change::ByTheDaemon => client.inject_event(EventKind::LimitsSnappedToFactory {
                knobs: vec![id(REAL_PPT)],
            }),
            Change::ByHand => {
                let mut core = shared.try_lock().expect("free during a run");
                let now = Instant::now();
                // PPT is at factory, 1000, in these scenes.
                core.apply_candidate(&[change(REAL_PPT, 90)], now).unwrap();
                core.promote_candidate(now).unwrap();
                core.tick(now + Duration::from_secs(1));
            }
        }
    }));
}

/// Runs the due test with a limit changing in its run `at`, until nothing is
/// due, and returns the cores tested.
async fn tested_with_a_change(follow_up: bool, at: usize, how: Change) -> Vec<u32> {
    let (env, hwd) = if follow_up {
        let (env, hwd, s) = only_core_0_due().await;
        env.store().save_session(&s).unwrap();
        (env, hwd)
    } else {
        absent_core_scene().await
    };
    let daemon = client(&hwd);
    let bench = bench(&hwd, &env);
    limit_changes_in_run(&bench, at, how, &hwd, &daemon);
    let h = env.spawn(daemon, bench.clone());
    wait_for(|| !env.session().co_recheck).await;
    pass_time(&h, Duration::from_secs(3600)).await;
    h.close().await;
    assert!(!env.session().co_recheck);
    tested_cpus(&bench)
}

#[tokio::test]
async fn a_limit_changed_by_the_daemon_during_a_retest_is_not_lost() {
    for at in [0, 2] {
        let tested = tested_with_a_change(false, at, Change::ByTheDaemon).await;
        assert_eq!(tested, [0, 1, 0, 1], "run {at}");
    }
}

#[tokio::test]
async fn a_limit_changed_by_hand_during_a_retest_is_not_lost() {
    for at in [0, 2] {
        let tested = tested_with_a_change(false, at, Change::ByHand).await;
        assert_eq!(tested, [0, 1, 0, 1], "run {at}");
    }
}

#[tokio::test]
async fn a_limit_changed_by_the_daemon_during_the_follow_up_test_is_not_lost() {
    for at in [0, 1] {
        let tested = tested_with_a_change(true, at, Change::ByTheDaemon).await;
        assert_eq!(tested, [0, 0, 1], "run {at}");
    }
}

#[tokio::test]
async fn a_limit_changed_by_hand_during_the_follow_up_test_is_not_lost() {
    for at in [0, 1] {
        let tested = tested_with_a_change(true, at, Change::ByHand).await;
        assert_eq!(tested, [0, 0, 1], "run {at}");
    }
}

#[tokio::test]
async fn a_brain_restart_after_a_limit_change_during_a_test_does_not_lose_it() {
    let (env, hwd, s) = only_core_0_due().await;
    env.store().save_session(&s).unwrap();
    let client_1 = client(&hwd);
    let first = bench(&hwd, &env);
    first.set_boot("boot-1");
    limit_changes_in_run(&first, 0, Change::ByHand, &hwd, &client_1);
    // The brain ends in the second run; the machine does not.
    first.fault_at(1, RunFault::Crash);
    let h = env.spawn(client_1, first);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let second = bench(&hwd, &env);
    second.set_boot("boot-1");
    let h = env.spawn(client(&hwd), second.clone());
    wait_for(|| !env.session().co_recheck).await;
    h.close().await;
    assert_eq!(tested_cpus(&second), [0, 1]);
}

#[tokio::test]
async fn a_crash_in_the_follow_up_test_is_blamed_on_the_core_under_test() {
    let (env, hwd, s) = only_core_0_due().await;
    env.store().save_session(&s).unwrap();
    let first = bench(&hwd, &env);
    first.fault_at(0, RunFault::Crash);
    let h = env.spawn(client(&hwd), first);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let second = bench(&hwd, &env);
    // Another boot than the one the test began in.
    second.set_boot("boot-1");
    let h = env.spawn(client(&hwd), second);
    wait_for(|| !env.session().co_recheck_running).await;
    h.close().await;
    let crashed: Vec<_> = env
        .trials()
        .into_iter()
        .filter(|t| t.outcome == TrialOutcome::Crashed)
        .map(|t| t.knob)
        .collect();
    assert_eq!(crashed, [id(&co(0))]);
}

// A step back that can be taken goes before the test.

/// The kept value of `core` when each run of `bench` starts.
fn kept_at_each_run(bench: &RealBench, hwd: &RealHwd, core: u8) -> Arc<Mutex<Vec<i32>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (values, shared, knob) = (seen.clone(), hwd.hwd.clone(), id(&co(core)));
    bench.on_run(Box::new(move |_, _| {
        let core = shared.try_lock().expect("free during a run");
        let lkg = core
            .knobs()
            .iter()
            .find(|k| k.spec.id == knob)
            .map(|k| k.lkg);
        values.lock().unwrap().push(lkg.expect("offered"));
    }));
    seen
}

fn owed(core: u8, kept: i32) -> OwedStepBack {
    OwedStepBack {
        knob: id(&co(core)),
        kept,
        target: Default::default(),
    }
}

#[tokio::test]
async fn an_owed_step_back_goes_before_the_retest() {
    let (env, hwd) = absent_core_scene().await;
    let mut s = env.session();
    s.owed_step_backs = vec![owed(1, -5)];
    env.store().save_session(&s).unwrap();
    let bench = bench(&hwd, &env);
    let kept = kept_at_each_run(&bench, &hwd, 1);
    let h = env.spawn(client(&hwd), bench);
    wait_for(|| !env.session().co_recheck).await;
    h.close().await;
    assert_eq!(*kept.lock().unwrap(), [-4, -4, -4]);
}

#[tokio::test]
async fn a_step_back_that_can_be_taken_after_the_idle_wait_goes_before_the_retest() {
    let (env, hwd) = absent_core_scene().await;
    let mut s = env.session();
    s.owed_step_backs = vec![owed(0, -5)];
    env.store().save_session(&s).unwrap();
    let daemon = without_core_0(&hwd);
    let bench = bench(&hwd, &env);
    let kept = kept_at_each_run(&bench, &hwd, 0);
    let activity = Arc::new(FakeActivity::new(Activity::Active));
    let gate = IdleGate::new(activity.clone(), Arc::new(FakeAwake::default()));
    let (tx, _) = watch::channel(empty_status());
    let exec = Executor::new(ExecutorParts {
        hwd: daemon.clone(),
        providers: provider_source(env.provider.clone()),
        bench: Box::new(bench),
        store: env.store(),
        clock: env.clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(EN),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(env.dir.path())),
        cpu_use: None,
    });
    let mut h = crate::support::spawn_executor(exec, env.clock.clone());
    until(&mut h, |s| s.waiting == Some(WaitReason::NotIdle)).await;
    // The core comes back while the test waits for the user to leave.
    daemon.show_hidden_knob();
    activity.set(Activity::Idle { since_unix_ms: 1 });
    wait_for(|| !env.session().co_recheck).await;
    h.close().await;
    let kept = kept.lock().unwrap();
    assert!(!kept.is_empty());
    assert!(kept.iter().all(|&value| value == -4), "{kept:?}");
}

#[tokio::test]
async fn a_step_back_that_fails_is_waited_for_and_holds_the_retest() {
    let (env, hwd) = absent_core_scene().await;
    let mut s = env.session();
    s.owed_step_backs = vec![owed(1, -5)];
    env.store().save_session(&s).unwrap();
    let daemon = client(&hwd);
    daemon.set_failing("apply_candidate", true);
    let bench = bench(&hwd, &env);
    let h = env.spawn(daemon, bench.clone());
    // Time passes only when the brain waits between its tries.
    pass_time(&h, Duration::from_secs(600)).await;
    h.close().await;
    assert!(bench.runs().is_empty());
    assert_eq!(env.session().owed_step_backs.len(), 1);
    assert!(env.session().co_recheck);
}
