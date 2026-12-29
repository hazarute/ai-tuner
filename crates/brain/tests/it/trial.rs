//! One trial of a candidate setting: what its run showed and what became of
//! it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{
    BoxFuture, CompletionRequest, ConsultReason, Purpose, RejectReason, Rejected, TrialOutcome,
    TrialRecord,
};
use aituner_brain::{
    BenchError, BenchRun, CancelToken, Clock, Command, HwdClient, IdleGate, Interrupt, LocalBench,
    Observation, PendingTrial, Session, SocketHwdClient, TestBench, expand, watch_revert,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind, NoKernelLog, PhysicalCore};
use aituner_schema::{
    ApiError, CoreSelector, EventKind, Goal, KnobChange, KnobId, PatternKind, PhaseTest,
    PlannedPattern, RevertReason, Sampling, Stage, TestMode, WaitReason,
};
use tokio::sync::Semaphore;

use crate::executor::{
    Answer, C0, EndlessBench, Parts, Rig, SETTLE, START, START_MS, change, cores, decision,
    finish_all, good_model, knob, outcomes, plan_json, plan_over, until, until_planned,
    until_stopped, until_waiting,
};
use crate::monitor::mce;
use crate::recheck::BrokenAwake;
use crate::support::{
    CountingHwd, ExecHarness, FakeActivity, FakeAwake, ScriptedBench, SimHwd, SimHwdOptions,
    clean_observation, restart_sim_hwd, start_sim_hwd,
};

const C1: &str = "cpu.co.core1";

#[tokio::test]
async fn conditional_apply_fits_default_socket_limit_for_255_cores() {
    let dir = tempfile::tempdir().unwrap();
    let opts = SimHwdOptions {
        sim: aituner_hw_sim::SimConfig {
            cpu_cores: 255,
            ..Default::default()
        },
        ..Default::default()
    };
    let hwd = start_sim_hwd(dir.path(), opts).await;
    let client = SocketHwdClient::new(&hwd.socket);
    client.set_goal(Goal::CoolQuiet).await.unwrap();
    let snapshot = client.knobs().await.unwrap();
    client
        .apply_candidate_if_unchanged(changes(&[(C0, -5)]), snapshot)
        .await
        .expect("one-knob trial must fit the default socket limit");
    assert_eq!(hwd.sim.value(&id(C0)), -5);
}

/// A model that gives `answers` to the first consultations and finishes the
/// plan after that.
pub(crate) fn consulting(answers: Vec<Answer>) -> FakeProvider {
    let script = Mutex::new(std::collections::VecDeque::from(answers));
    FakeProvider::responder(move |request: &CompletionRequest| {
        if request.purpose == Purpose::Plan {
            return good_model(request);
        }
        let next = script.lock().unwrap().pop_front();
        next.unwrap_or_else(|| finish_all(request))
    })
}

pub(crate) fn set(knob: &str, value: i32) -> String {
    format!(r#"{{"knob":"{knob}","value":{value}}}"#)
}

pub(crate) fn act(value: i32) -> Answer {
    Ok(decision(&format!("[{}]", set(C0, value)), ""))
}

fn id(name: &str) -> KnobId {
    name.parse().unwrap()
}

fn changes(values: &[(&str, i32)]) -> Vec<KnobChange> {
    values
        .iter()
        .map(|&(knob, value)| KnobChange {
            knob: id(knob),
            value,
        })
        .collect()
}

/// Sets the daemon up for the goal and returns where its event log stands.
pub(crate) async fn goal_set(hwd: &SimHwd) -> u64 {
    let mut core = hwd.hwd.lock().await;
    core.set_goal(Goal::CoolQuiet).unwrap();
    core.status().last_event_seq
}

/// A session with a plan over `knobs`, consulted just now.
pub(crate) fn planned(seq: u64, knobs: &[&str]) -> Session {
    Session {
        plan: Some(plan_over(knobs)),
        last_event_seq: Some(seq),
        last_consult_ms: START_MS,
        last_check_ms: START_MS,
        // Not `Stopped`, so that a test can wait for the executor to stop.
        stage: Stage::Testing,
        ..Session::new(Goal::CoolQuiet, TestMode::NormalUse)
    }
}

/// [`planned`] with `values` waiting to be tried.
pub(crate) fn with_trial(seq: u64, values: &[(&str, i32)]) -> Session {
    let knobs: Vec<&str> = values.iter().map(|v| v.0).collect();
    Session {
        trial: Some(PendingTrial {
            changes: changes(values),
            done_after: Vec::new(),
            base: values.iter().map(|v| (id(v.0), 0)).collect(),
            interruptions: 0,
            applied_ms: None,
            applied_boot: None,
            candidate_id: None,
            apply_unconfirmed: false,
            lacking_cores: None,
            lacking_whole: None,
            idle_test: false,
            limit_trial: false,
            limit_kept: Vec::new(),
            limit_factory: std::collections::BTreeMap::new(),
            max_slowdown_pct: None,
            retests_co: false,
            broken_attempts: 0,
            not_run: Default::default(),
            progress: Default::default(),
            returns: Default::default(),
            attempt: None,
        }),
        ..planned(seq, &knobs)
    }
}

/// Moves the daemon's last-known-good value of `core0` through `values`.
async fn promote_in_steps(hwd: &SimHwd, values: &[i32]) {
    let mut core = hwd.hwd.lock().await;
    for &value in values {
        core.apply_candidate(&change(value), Instant::now())
            .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
}

/// Makes the daemon, and only the daemon, remember that -20 failed.
async fn daemon_knows_a_failure(hwd: &SimHwd) {
    goal_set(hwd).await;
    promote_in_steps(hwd, &[-5, -10, -15]).await;
    let mut core = hwd.hwd.lock().await;
    core.apply_candidate(&change(-20), Instant::now()).unwrap();
    core.mark_candidate_failed("test".into()).unwrap();
}

fn lkg(knobs: &[aituner_schema::KnobState], name: &str) -> i32 {
    knobs.iter().find(|k| k.spec.id == id(name)).unwrap().lkg
}

fn machine_check() -> Observation {
    let error = KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: START_MS,
        line: "mce".into(),
        cpu: Some(0),
    };
    Observation {
        kernel_errors: vec![error],
        ..clean_observation(&any_run())
    }
}

fn any_run() -> BenchRun {
    BenchRun {
        phase_id: "co".into(),
        kind: PatternKind::Idle,
        cpu: None,
        period_ms: None,
        duration: Duration::from_secs(60),
        sampling: Duration::from_secs(2),
        metrics: Vec::new(),
        load: false,
    }
}

fn counting(hwd: &SimHwd) -> Arc<CountingHwd> {
    Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))))
}

#[tokio::test]
async fn safety_real_normal_co_away_is_refused_before_apply() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = goal_set(&hwd).await;
    let mut session = with_trial(seq, &[(C0, -5)]);
    session.trial.as_mut().unwrap().applied_ms = Some(START_MS);
    rig.store().save_session(&session).unwrap();
    let client = counting(&hwd);
    client.pretend_real_hardware();
    let mut h = rig.spawn(Parts {
        hwd: client.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert_eq!(client.count("apply_candidate"), 0);
    assert_eq!(hwd.sim.value(&knob()), 0);
    let requests = rig.model.requests();
    assert!(requests.iter().any(|r| {
        r.messages
            .iter()
            .any(|m| m.content.contains("co_needs_test_load"))
    }));
}

#[tokio::test]
async fn safety_real_normal_co_toward_stability_is_allowed() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = goal_set(&hwd).await;
    promote_in_steps(&hwd, &[-5]).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, 0)]))
        .unwrap();
    let client = counting(&hwd);
    client.pretend_real_hardware();
    let mut h = rig.spawn(Parts {
        hwd: client.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert_eq!(client.count("apply_candidate"), 1);
    assert_eq!(hwd.sim.value(&knob()), 0);
}

#[tokio::test]
async fn safety_simulator_normal_co_away_is_allowed() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let client = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: client.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert_eq!(client.count("apply_candidate"), 1);
    assert_eq!(hwd.sim.value(&knob()), -5);
}

#[tokio::test]
async fn safety_real_ryzen_boost_above_lkg_is_refused_before_apply() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[("cpu.boost_limit_mhz", 25)]))
        .unwrap();
    let client = counting(&hwd);
    client.pretend_real_hardware();
    client.pretend_ryzen_boost();
    let mut h = rig.spawn(Parts {
        hwd: client.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert_eq!(client.count("apply_candidate"), 0);
    let requests = rig.model.requests();
    assert!(requests.iter().any(|r| {
        r.messages
            .iter()
            .any(|m| m.content.contains("real_hardware_automatic_boost_increase"))
    }));
}

#[tokio::test]
async fn safety_real_ryzen_boost_at_lkg_but_above_current_is_refused() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::HighestPerformance).unwrap();
        core.apply_candidate(&changes(&[("cpu.boost_override_mhz", 25)]), Instant::now())
            .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
        core.status().last_event_seq
    };
    let mut session = with_trial(seq, &[("cpu.boost_limit_mhz", 25)]);
    session.goal = Goal::HighestPerformance;
    rig.store().save_session(&session).unwrap();
    let client = counting(&hwd);
    client.pretend_real_hardware();
    client.pretend_ryzen_boost();
    let core = hwd.hwd.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    client.on_call(
        "status",
        Box::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                core.try_lock()
                    .unwrap()
                    .apply_candidate(&changes(&[("cpu.boost_override_mhz", 0)]), Instant::now())
                    .unwrap();
            }
        }),
    );
    // A value that is no raise of the kept one is a limit trial: it starts
    // only while the user is away.
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    let mut h = rig.spawn(Parts {
        hwd: client.clone(),
        gate: Some(IdleGate::new(user, Arc::new(FakeAwake::default()))),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert_eq!(client.count("apply_candidate"), 0);
    assert!(rig.model.requests().iter().any(|r| {
        r.messages
            .iter()
            .any(|m| m.content.contains("real_hardware_automatic_boost_increase"))
    }));
    // The boost lowered by hand stays lowered, on the candidate it is on.
    let boost = "cpu.boost_override_mhz".parse().unwrap();
    assert_eq!(hwd.sim.value(&boost), 0);
    assert!(hwd.hwd.lock().await.status().candidate_active);
}

#[tokio::test]
async fn safety_status_failure_at_trial_boundary_does_not_apply() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let client = counting(&hwd);
    client.pretend_real_hardware();
    let seen = Arc::new(AtomicUsize::new(0));
    let weak = Arc::downgrade(&client);
    client.on_call(
        "status",
        Box::new(move || {
            if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                weak.upgrade().unwrap().set_failing("status", true);
            }
        }),
    );
    let mut h = rig.spawn(Parts {
        hwd: client.clone(),
        ..rig.parts(&hwd)
    });
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    assert_eq!(client.count("status"), 2);
    assert_eq!(client.count("apply_candidate"), 0);
    assert_eq!(hwd.sim.value(&knob()), 0);
}

#[tokio::test]
async fn safety_simulator_ryzen_named_boost_up_is_allowed() {
    let (rig, hwd) = Rig::new(consulting(vec![])).await;
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::HighestPerformance).unwrap();
        core.status().last_event_seq
    };
    let mut session = with_trial(seq, &[("cpu.boost_limit_mhz", 25)]);
    session.goal = Goal::HighestPerformance;
    session.plan.as_mut().unwrap().goal = Goal::HighestPerformance;
    rig.store().save_session(&session).unwrap();
    let client = counting(&hwd);
    client.pretend_ryzen_boost();
    let mut h = rig.spawn(Parts {
        hwd: client.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert_eq!(client.count("apply_candidate"), 1);
    assert_eq!(hwd.sim.value(&id("cpu.boost_override_mhz")), 25);
}

/// A bench whose every run lasts until the test releases it.
struct HeldBench {
    release: Arc<Semaphore>,
    started: Arc<AtomicUsize>,
}

impl TestBench for HeldBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(async move {
            self.started.fetch_add(1, Ordering::SeqCst);
            self.release.acquire().await.unwrap().forget();
            Ok(Observation {
                interrupted: cancel.reason(),
                ..clean_observation(run)
            })
        })
    }

    fn errors_since<'a>(
        &'a mut self,
        _since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[tokio::test]
async fn passing_trial_promotes_records_and_consults() {
    let (rig, hwd) = Rig::new(consulting(vec![act(-5)])).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_planned(&mut h).await;

    assert_eq!(lkg(&hwd.hwd.lock().await.knobs(), C0), -5);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Passed)]);
    assert_eq!(rig.consults()[1].reasons, [ConsultReason::TrialPassed]);
    // The window of the trial goes with the next consultation.
    assert_eq!(rig.consults()[1].windows.len(), 1);
    let runs = runs.lock().unwrap().clone();
    let trial = &runs[3];
    assert_eq!(
        (trial.phase_id.as_str(), trial.kind),
        ("co", PatternKind::CpuAllCoreHeavy)
    );
    assert_eq!((trial.cpu, trial.load), (None, false));
    assert_eq!(trial.duration, Duration::from_secs(60));
    assert_eq!(rig.session().trial, None);
}

#[tokio::test]
async fn single_core_pattern_runs_on_every_core_in_turn() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let mut session = with_trial(seq, &[(C0, -5)]);
    let pattern = &mut session.plan.as_mut().unwrap().phases[0].test.patterns[0];
    pattern.kind = PatternKind::CpuTransitions;
    pattern.period_ms = Some(500);
    rig.store().save_session(&session).unwrap();
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    let mut runs = runs.lock().unwrap().clone();
    runs.retain(|r| r.kind == PatternKind::CpuTransitions);
    // The observation before the end of the plan is not part of the trial.
    runs.truncate(8);
    assert_eq!(cpus(&runs), (0..8).map(Some).collect::<Vec<_>>());
    assert!(runs.iter().all(|r| r.period_ms == Some(500)));
}

#[tokio::test]
async fn mce_marks_failed_and_consults_immediately() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let hwd_calls = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(ScriptedBench::new(vec![Ok(machine_check())])),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(lkg(&hwd.hwd.lock().await.knobs(), C0), 0);
    assert_eq!(hwd_calls.count("mark_failed"), 1);
    assert_eq!(hwd_calls.count("promote"), 0);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)]);
    let first = &rig.consults()[0];
    assert!(first.reasons.contains(&ConsultReason::ErrorEvent));
    assert_eq!(first.minutes_since_last_consult, 0);
}

#[tokio::test]
async fn wrong_computation_is_a_failure() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let wrong = Observation {
        mismatches: 1,
        ..clean_observation(&any_run())
    };
    let mut h = rig.spawn(Parts {
        bench: Box::new(ScriptedBench::new(vec![Ok(wrong)])),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::ComputeMismatch)]);
}

#[tokio::test]
async fn failure_recorded_only_for_moved_away_values() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    goal_set(&hwd).await;
    promote_in_steps(&hwd, &[-5, -10, -15, -17]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut session = with_trial(seq, &[(C0, -15), (C1, -5)]);
    session.trial.as_mut().unwrap().base.insert(id(C0), -17);
    rig.store().save_session(&session).unwrap();
    let mut h = rig.spawn(Parts {
        bench: Box::new(ScriptedBench::new(vec![Ok(machine_check())])),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    let points = rig.store().failure_points().unwrap();
    assert_eq!(points, [(id(C1), vec![-5])].into());
    assert_eq!(
        outcomes(&rig),
        [(-15, TrialOutcome::Interrupted), (-5, TrialOutcome::Mce)]
    );
}

#[tokio::test]
async fn hwd_margin_rejection_at_apply() {
    let (rig, hwd) = Rig::new(consulting(vec![act(-18)])).await;
    daemon_knows_a_failure(&hwd).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let core = hwd.hwd.lock().await;
    assert!(!core.status().candidate_active);
    assert!(
        !core
            .events_since(seq)
            .iter()
            .any(|e| matches!(e.kind, EventKind::CandidateApplied { .. }))
    );
    assert_eq!(outcomes(&rig), [(-18, TrialOutcome::Rejected)]);
    let next = &rig.consults()[1];
    assert_eq!(next.reasons, [ConsultReason::Rejected]);
    assert!(
        matches!(
            next.rejections[..],
            [Rejected::Action {
                value: -18,
                reason: RejectReason::Limit { .. },
                ..
            }]
        ),
        "{:?}",
        next.rejections
    );
}

/// The daemon stops at the value it refuses and judges no other.
#[tokio::test]
async fn daemon_refusal_is_recorded_for_the_refused_value_only() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    daemon_knows_a_failure(&hwd).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut session = with_trial(seq, &[(C0, -18), (C1, -5)]);
    session.trial.as_mut().unwrap().base.insert(id(C0), -15);
    rig.store().save_session(&session).unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    until(&mut h, |_| !rig.consults().is_empty()).await;

    assert_eq!(outcomes(&rig), [(-18, TrialOutcome::Rejected)]);
}

#[tokio::test]
async fn known_failure_blocks_trial_before_apply() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let session = with_trial(seq, &[(C0, -19)]);
    rig.store().save_session(&session).unwrap();
    rig.store()
        .record_trial(&TrialRecord {
            goal: Goal::CoolQuiet,
            knob: knob(),
            value: -20,
            outcome: TrialOutcome::Mce,
            at_unix_ms: START_MS,
            measured: None,
            loads: None,
        })
        .unwrap();
    let hwd_calls = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_eq!(hwd_calls.count("apply_candidate"), 0);
    let first = &rig.consults()[0];
    assert_eq!(first.reasons, [ConsultReason::Rejected]);
    assert!(
        matches!(first.rejections[..], [Rejected::Action { value: -19, .. }]),
        "{:?}",
        first.rejections
    );
}

#[tokio::test]
async fn hwd_refusal_counts_as_rejected_only() {
    let (rig, hwd) = Rig::new(consulting(vec![act(-18), act(-18), act(-18), act(-18)])).await;
    daemon_knows_a_failure(&hwd).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let consults = rig.consults();
    let reasons: Vec<_> = consults.iter().take(4).map(|c| c.reasons.clone()).collect();
    assert_eq!(
        reasons,
        [
            vec![ConsultReason::PhaseStart],
            vec![ConsultReason::Rejected],
            vec![ConsultReason::Rejected],
            vec![ConsultReason::Scheduled],
        ]
    );
    assert!(consults[3].minutes_since_last_consult >= 30);
}

#[tokio::test]
async fn hwd_reverted_mid_run_is_interrupted() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let mut bench = ScriptedBench::new(Vec::new());
    let (sim, core) = (hwd.sim.clone(), hwd.hwd.clone());
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            let mut core = core.try_lock().expect("the daemon is free");
            sim.set_metric("cpu.temp_c", 99.0);
            core.tick(Instant::now());
            sim.set_metric("cpu.temp_c", 50.0);
        }
    }));
    let hwd_calls = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Thermal)]);
    assert_eq!(hwd_calls.count("mark_failed"), 0);
    assert_eq!(hwd_calls.count("promote"), 0);
    assert!(rig.consults()[0].reasons.contains(&ConsultReason::Thermal));
}

#[tokio::test]
async fn revert_watcher_cancels_run() {
    let dir = tempfile::tempdir().unwrap();
    let hwd = crate::support::start_sim_hwd(dir.path(), Default::default()).await;
    goal_set(&hwd).await;
    hwd.hwd
        .lock()
        .await
        .apply_candidate(&change(-5), Instant::now())
        .unwrap();
    let client = Arc::new(SocketHwdClient::new(&hwd.socket));
    let mut bench = LocalBench::new(client.clone(), Arc::new(NoKernelLog));
    let run = BenchRun {
        kind: PatternKind::CpuSingleCoreLight,
        cpu: Some(0),
        duration: Duration::from_secs(10),
        load: true,
        ..any_run()
    };
    let token = CancelToken::new();
    let revert = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut core = hwd.hwd.lock().await;
        core.revert_to_lkg(RevertReason::Thermal).unwrap();
        Instant::now()
    };
    let watched = async {
        let (seen, ()) = tokio::join!(
            bench.run(&run, token.clone()),
            watch_revert(client.clone(), Duration::from_millis(100), token.clone()),
        );
        (seen, Instant::now())
    };

    let (reverted, (seen, ended)) = tokio::join!(revert, watched);

    assert_eq!(seen.unwrap().interrupted, Some(Interrupt::HwdReverted));
    assert!(ended - reverted < Duration::from_millis(1500));
}

#[tokio::test]
async fn executor_watches_the_candidate_during_a_run() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let mut session = with_trial(seq, &[(C0, -5)]);
    session.plan.as_mut().unwrap().phases[0].sampling.interval_s = 1;
    rig.store().save_session(&session).unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(Mutex::new(None));
    let mut h = rig.spawn(Parts {
        bench: Box::new(EndlessBench {
            started: started.clone(),
            cancelled: cancelled.clone(),
        }),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| started.load(Ordering::SeqCst)).await;

    hwd.hwd
        .lock()
        .await
        .revert_to_lkg(RevertReason::HeartbeatLost)
        .unwrap();
    until(&mut h, |_| cancelled.lock().unwrap().is_some()).await;

    assert_eq!(*cancelled.lock().unwrap(), Some(Interrupt::HwdReverted));
    until_planned(&mut h).await;
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Interrupted)]);
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::Interrupted)
    );
}

#[tokio::test]
async fn factory_reset_mid_run_ends_the_trial() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let mut bench = ScriptedBench::new(Vec::new());
    let core = hwd.hwd.clone();
    bench.on_run(Box::new(move |_| {
        let mut core = core.try_lock().expect("the daemon is free");
        core.factory_reset().unwrap();
    }));
    let hwd_calls = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_stopped(&mut h).await;

    let session = rig.session();
    assert!(session.user_stopped && session.factory_reset_seen);
    assert_eq!((session.plan, session.trial), (None, None));
    assert!(outcomes(&rig).is_empty());
    assert_eq!(hwd_calls.count("promote"), 0);
    assert_eq!(rig.requests(), 0);
}

#[tokio::test]
async fn bench_error_reverts_and_consults() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let hwd_calls = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(ScriptedBench::new(vec![Err(BenchError::NeedsPeriod)])),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(hwd_calls.count("apply_candidate"), 1);
    assert_eq!(hwd_calls.count("mark_failed"), 0);
    // Not a verdict on the value.
    assert!(outcomes(&rig).is_empty());
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

#[tokio::test]
async fn lasting_bench_error_stops_consulting_at_once() {
    let answers = std::iter::repeat_with(|| act(-5)).take(5).collect();
    let (rig, hwd) = Rig::new(consulting(answers)).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let errors = std::iter::repeat_with(|| Err(BenchError::NeedsPeriod))
        .take(5)
        .collect();
    let mut h = rig.spawn(Parts {
        bench: Box::new(ScriptedBench::new(errors)),
        ..rig.parts(&hwd)
    });
    // In normal use the wait before a scheduled consultation is a run too,
    // so the errors are used up by trials and observations.
    until(&mut h, |_| rig.consults().len() >= 3).await;
    until_planned(&mut h).await;

    let consults = rig.consults();
    assert_eq!(consults[0].reasons, [ConsultReason::ErrorEvent]);
    assert_eq!(consults[1].reasons, [ConsultReason::ErrorEvent]);
    assert_eq!(consults[2].reasons, [ConsultReason::Scheduled]);
    assert!(consults[2].minutes_since_last_consult >= 30);
}

#[tokio::test]
async fn user_coming_back_repeats_the_trial_three_times_at_most() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let back = || {
        Ok(Observation {
            interrupted: Some(Interrupt::UserReturned),
            ..clean_observation(&any_run())
        })
    };
    let hwd_calls = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(ScriptedBench::new(vec![back(), back(), back()])),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_eq!(hwd_calls.count("apply_candidate"), 3);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Interrupted); 3]);
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::Interrupted)
    );
}

#[tokio::test]
async fn start_during_run_is_queued_not_stop() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let release = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let hwd_calls = counting(&hwd);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(HeldBench {
            release: release.clone(),
            started: started.clone(),
        }),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| started.load(Ordering::SeqCst) == 1).await;
    h.send(START).await;
    tokio::time::sleep(SETTLE).await;
    assert!(hwd.hwd.lock().await.status().candidate_active);

    release.add_permits(1);
    // The run does not count: the value is tried again after the start.
    until(&mut h, |_| started.load(Ordering::SeqCst) == 2).await;
    assert_eq!(hwd_calls.count("revert"), 1);
    assert_eq!(hwd_calls.count("promote"), 0);
    assert_eq!(hwd_calls.count("set_goal"), 1);
    assert!(!rig.session().user_stopped);

    release.add_permits(1);
    until_planned(&mut h).await;
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Passed)]);
}

#[tokio::test]
async fn stop_takes_an_active_candidate_back() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(Mutex::new(None));
    let hwd_calls = counting(&hwd);
    let stored = Arc::new(Mutex::new(None));
    let (seen, db) = (stored.clone(), rig.db());
    hwd_calls.on_call(
        "revert",
        Box::new(move || {
            let store = aituner_brain::HistoryStore::open(&db).unwrap();
            *seen.lock().unwrap() = store.load_session().unwrap();
        }),
    );
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(EndlessBench {
            started: started.clone(),
            cancelled: cancelled.clone(),
        }),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| started.load(Ordering::SeqCst)).await;
    assert!(hwd.hwd.lock().await.status().candidate_active);

    h.send(Command::Stop).await;
    until_stopped(&mut h).await;

    assert_eq!(*cancelled.lock().unwrap(), Some(Interrupt::Stopped));
    assert!(!hwd.hwd.lock().await.status().candidate_active);
    // Stored before the daemon was asked for anything.
    let stored = stored.lock().unwrap().clone().expect("a revert");
    assert!(stored.user_stopped);
    assert_eq!(stored.trial, None);
    assert_eq!(hwd_calls.count("promote"), 0);
    assert!(outcomes(&rig).is_empty());
}

#[tokio::test]
async fn failed_revert_after_stop_is_retried() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let hwd_calls = counting(&hwd);
    hwd_calls.set_failing("revert", true);
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(EndlessBench {
            started: started.clone(),
            cancelled: Arc::default(),
        }),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| started.load(Ordering::SeqCst)).await;
    h.send(Command::Stop).await;
    until(&mut h, |_| hwd_calls.count("revert") >= 3).await;
    assert!(hwd.hwd.lock().await.status().candidate_active);
    assert!(rig.session().user_stopped);

    hwd_calls.set_failing("revert", false);

    let mut tries = 0;
    while hwd.hwd.lock().await.status().candidate_active {
        tries += 1;
        assert!(tries < 400, "the candidate stays");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(rig.requests(), 0);
}

/// Sends a stop the first time the knobs are read after `armed` is set.
fn stop_at_knobs(hwd: &CountingHwd, armed: Arc<AtomicBool>) -> StopSlot {
    let slot: StopSlot = Arc::default();
    let sender = slot.clone();
    hwd.on_call(
        "knobs",
        Box::new(move || {
            if armed.swap(false, Ordering::SeqCst)
                && let Some(commands) = sender.lock().unwrap().as_ref()
            {
                commands.try_send(Command::Stop).unwrap();
            }
        }),
    );
    slot
}

type StopSlot = Arc<Mutex<Option<tokio::sync::mpsc::Sender<Command>>>>;

/// The knobs are the last thing read before the model is asked, so a stop
/// that comes then is the latest one that can still keep the question back.
#[tokio::test]
async fn no_model_call_after_a_stop() {
    for consult in [false, true] {
        let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
        let seq = goal_set(&hwd).await;
        let session = if consult {
            Session {
                pending_reasons: vec![ConsultReason::PhaseStart],
                ..planned(seq, &[C0])
            }
        } else {
            // With a baseline the next thing is asking for the plan.
            rig.store().save_baseline(true, &[], START_MS).unwrap();
            Session {
                stage: Stage::Planning,
                ..Session::new(Goal::CoolQuiet, TestMode::NormalUse)
            }
        };
        rig.store().save_session(&session).unwrap();
        let hwd_calls = counting(&hwd);
        let slot = stop_at_knobs(&hwd_calls, Arc::new(AtomicBool::new(true)));
        let mut h: ExecHarness = rig.spawn(Parts {
            hwd: hwd_calls.clone(),
            ..rig.parts(&hwd)
        });
        *slot.lock().unwrap() = Some(h.commands.clone());

        until_stopped(&mut h).await;

        assert_eq!(rig.requests(), 0, "consult: {consult}");
        assert!(rig.session().user_stopped);
        // The slot must not keep the channel open.
        slot.lock().unwrap().take();
    }
}

/// A lost promotion answer is not evidence that this trial was promoted.
#[tokio::test]
async fn lost_promotion_response_does_not_count_as_passed() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let hwd_calls = counting(&hwd);
    hwd_calls.set_failing("promote", true);
    let core = hwd.hwd.clone();
    hwd_calls.on_call(
        "promote",
        Box::new(move || {
            let mut core = core.try_lock().expect("the daemon is free");
            core.promote_candidate(Instant::now()).unwrap();
        }),
    );
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert!(!outcomes(&rig).contains(&(-5, TrialOutcome::Passed)));
    assert!(
        !rig.consults()[0]
            .reasons
            .contains(&ConsultReason::TrialPassed)
    );
}

#[tokio::test]
async fn promotion_does_not_keep_a_manual_addition_to_the_tested_candidate() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let client = counting(&hwd);
    let core = hwd.hwd.clone();
    client.on_call(
        "promote",
        Box::new(move || {
            let mut core = core.try_lock().expect("the daemon is free");
            core.apply_candidate(&changes(&[(C1, -5)]), Instant::now())
                .unwrap();
        }),
    );
    let mut h = rig.spawn(Parts {
        hwd: client,
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    let core = hwd.hwd.lock().await;
    assert!(core.status().candidate_active);
    assert_eq!(hwd.sim.value(&C1.parse().unwrap()), -5);
    assert_eq!(lkg(&core.knobs(), C1), 0);
    assert!(!outcomes(&rig).contains(&(-5, TrialOutcome::Passed)));
}

#[tokio::test]
async fn promotion_does_not_accept_a_replaced_identical_candidate() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let client = counting(&hwd);
    let core = hwd.hwd.clone();
    client.on_call(
        "promote",
        Box::new(move || {
            let mut core = core.try_lock().expect("the daemon is free");
            core.revert_to_lkg(RevertReason::Requested).unwrap();
            core.apply_candidate(&change(-5), Instant::now()).unwrap();
        }),
    );
    let mut h = rig.spawn(Parts {
        hwd: client,
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    let core = hwd.hwd.lock().await;
    assert!(core.status().candidate_active);
    assert_eq!(hwd.sim.value(&knob()), -5);
    assert_eq!(lkg(&core.knobs(), C0), 0);
    assert!(!outcomes(&rig).contains(&(-5, TrialOutcome::Passed)));
}

#[tokio::test]
async fn failed_promote_takes_the_candidate_back() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let hwd_calls = counting(&hwd);
    hwd_calls.set_failing("promote", true);
    let stored = Arc::new(Mutex::new(None));
    let (seen, db) = (stored.clone(), rig.db());
    hwd_calls.on_call(
        "revert",
        Box::new(move || {
            let store = aituner_brain::HistoryStore::open(&db).unwrap();
            *seen.lock().unwrap() = store.load_session().unwrap();
        }),
    );
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    // The interruption and its cleanup obligation precede the rollback.
    let stored = stored.lock().unwrap().clone().expect("a revert");
    assert!(stored.trial.is_none());
    assert!(stored.candidate_cleanup.is_some());
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Interrupted)]);
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::Interrupted)
    );
}

#[tokio::test]
async fn plan_json_is_not_a_decision() {
    // A guard on the harness itself: a consultation answered with a plan is
    // an invalid answer, not an empty decision.
    let plan = Ok(plan_json(Goal::CoolQuiet, TestMode::NormalUse, 30));
    let (rig, hwd) = Rig::new(consulting(vec![plan.clone(), plan])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::InvalidAnswer).await;
    assert_eq!(rig.session().invalid_answers, 1);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
}

/// A bench whose run lasts until it is cancelled and then turns out to have
/// seen a wrong computation.
struct WrongUntilCancelled {
    started: Arc<AtomicBool>,
}

impl TestBench for WrongUntilCancelled {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(async move {
            self.started.store(true, Ordering::SeqCst);
            while !cancel.flag().load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(Observation {
                mismatches: 1,
                interrupted: cancel.reason(),
                ..clean_observation(run)
            })
        })
    }

    fn errors_since<'a>(
        &'a mut self,
        _since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// A trial of -5 on `core0` waiting to be run, and the daemon's calls.
async fn trial_to_run(model: FakeProvider) -> (Rig, SimHwd, Arc<CountingHwd>) {
    let (rig, hwd) = Rig::new(model).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let hwd_calls = counting(&hwd);
    (rig, hwd, hwd_calls)
}

#[tokio::test]
async fn durable_attempt_is_reverted_during_storage_outage_even_after_retry() {
    for lost_reply in [false, true] {
        let (rig, hwd, calls) = trial_to_run(consulting(Vec::new())).await;
        let db = rig.db();
        calls.on_call(
            "apply_candidate",
            Box::new(move || {
                rusqlite::Connection::open(&db)
                    .unwrap()
                    .execute_batch(
                        "CREATE TRIGGER fail_attempt_save BEFORE UPDATE ON session
                         BEGIN SELECT RAISE(FAIL, 'test: storage outage'); END;",
                    )
                    .unwrap();
            }),
        );
        if lost_reply {
            calls.lose_next_reply("apply_candidate");
        }
        calls.set_failing("revert", true);
        let mut h = rig.spawn(Parts {
            hwd: calls.clone(),
            ..rig.parts(&hwd)
        });
        until(&mut h, |s| {
            matches!(
                s.waiting,
                Some(WaitReason::BenchFailed | WaitReason::HwdUnavailable)
            ) && calls.count("revert") != 0
        })
        .await;

        let trial = rig.session().trial.unwrap();
        assert!(trial.apply_unconfirmed);
        let candidate = hwd.hwd.lock().await.status();
        assert_eq!(candidate.candidate_id, trial.candidate_id);
        assert!(
            candidate.candidate_active,
            "apply executed despite lost_reply={lost_reply}"
        );
        assert_eq!(hwd.sim.value(&knob()), -5);
        calls.set_failing("revert", false);

        // Keep storage unwritable. Cleanup is still allowed using the durable
        // reservation, without testing or keeping the unconfirmed candidate.
        tokio::time::timeout(Duration::from_secs(1), async {
            while hwd.hwd.lock().await.status().candidate_active {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("owned revert must be retried during the storage outage");
        assert_eq!(hwd.sim.value(&knob()), 0);
        assert_eq!(calls.count("promote"), 0);
        assert!(outcomes(&rig).is_empty());
    }
}

#[tokio::test]
async fn unsaved_attempt_cannot_be_applied_or_tested() {
    for after_apply in [false, true] {
        let (rig, hwd, calls) = trial_to_run(consulting(Vec::new())).await;
        let when = if after_apply {
            "json_extract(NEW.json, '$.trial.candidate_id') IS NOT NULL
             AND json_extract(NEW.json, '$.trial.apply_unconfirmed') = 0"
        } else {
            "json_extract(NEW.json, '$.trial.candidate_id') IS NOT NULL"
        };
        rusqlite::Connection::open(rig.db())
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_attempt_save BEFORE UPDATE ON session
                 WHEN {when} BEGIN SELECT RAISE(FAIL, 'test cannot save the attempt'); END;"
            ))
            .unwrap();
        let mut h = rig.spawn(Parts {
            hwd: calls.clone(),
            ..rig.parts(&hwd)
        });
        until_waiting(&mut h, WaitReason::BenchFailed).await;

        assert_eq!(calls.count("apply_candidate"), usize::from(after_apply));
        assert_eq!(calls.count("promote"), 0);
        assert!(!hwd.hwd.lock().await.status().candidate_active);
        assert_eq!(hwd.sim.value(&knob()), 0);
        assert!(outcomes(&rig).is_empty());
    }
}

/// The value is blamed, the trial is over and it was applied only once.
fn assert_condemned(rig: &Rig, hwd_calls: &CountingHwd) {
    assert_eq!(
        rig.store().failure_points().unwrap(),
        [(knob(), vec![-5])].into()
    );
    assert_eq!(rig.session().trial, None);
    assert_eq!(hwd_calls.count("apply_candidate"), 1);
    assert_eq!(hwd_calls.count("promote"), 0);
}

#[tokio::test]
async fn error_in_a_run_the_user_cut_short_condemns_the_value() {
    let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
    let seen = Observation {
        interrupted: Some(Interrupt::UserReturned),
        ..machine_check()
    };
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(ScriptedBench::new(vec![Ok(seen)])),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_condemned(&rig, &hwd_calls);
    assert_eq!(hwd_calls.count("mark_failed"), 1);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)]);
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

#[tokio::test]
async fn error_in_a_stopped_run_condemns_the_value() {
    let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
    let stored = Arc::new(Mutex::new(None));
    let (seen, db) = (stored.clone(), rig.db());
    hwd_calls.on_call(
        "mark_failed",
        Box::new(move || {
            let store = aituner_brain::HistoryStore::open(&db).unwrap();
            *seen.lock().unwrap() = store.load_session().unwrap();
        }),
    );
    let started = Arc::new(AtomicBool::new(false));
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(WrongUntilCancelled {
            started: started.clone(),
        }),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| started.load(Ordering::SeqCst)).await;
    h.send(Command::Stop).await;
    until_stopped(&mut h).await;

    assert_condemned(&rig, &hwd_calls);
    assert!(rig.session().user_stopped);
    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(rig.requests(), 0);
    // The stop was stored before the daemon was told of the failure.
    let stored = stored.lock().unwrap().clone().expect("marked as failed");
    assert!(stored.user_stopped);

    h.send(START).await;
    until_planned(&mut h).await;
    assert_condemned(&rig, &hwd_calls);
}

#[tokio::test]
async fn error_in_a_run_ended_by_shutdown_condemns_the_value() {
    let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
    let started = Arc::new(AtomicBool::new(false));
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(WrongUntilCancelled {
            started: started.clone(),
        }),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| started.load(Ordering::SeqCst)).await;
    h.close().await;

    assert_condemned(&rig, &hwd_calls);
    assert_eq!(hwd_calls.count("mark_failed"), 1);
    assert!(!rig.session().user_stopped);

    // The next service run does not try it again.
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert_condemned(&rig, &hwd_calls);
}

#[tokio::test]
async fn error_in_a_run_the_daemon_reverted_condemns_the_value() {
    let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
    let seen = Observation {
        interrupted: Some(Interrupt::HwdReverted),
        ..machine_check()
    };
    let mut bench = ScriptedBench::new(vec![Ok(seen)]);
    let core = hwd.hwd.clone();
    bench.on_run(Box::new(move |_| {
        let mut core = core.try_lock().expect("the daemon is free");
        // Only the first run is on a candidate.
        let _ = core.revert_to_lkg(RevertReason::Thermal);
    }));
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_condemned(&rig, &hwd_calls);
    // There is no candidate left to mark.
    assert_eq!(hwd_calls.count("mark_failed"), 0);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)]);
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

#[tokio::test]
async fn error_in_a_run_with_a_factory_reset_condemns_the_value() {
    let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
    let mut bench = ScriptedBench::new(vec![Ok(machine_check())]);
    let core = hwd.hwd.clone();
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            let mut core = core.try_lock().expect("the daemon is free");
            core.factory_reset().unwrap();
        }
    }));
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_stopped(&mut h).await;

    assert_condemned(&rig, &hwd_calls);
    assert!(rig.session().factory_reset_seen);
    assert_eq!(rig.requests(), 0);

    h.send(START).await;
    until_planned(&mut h).await;
    // The plan from before the reset is not carried on.
    assert_eq!(rig.plans(), 1);
    assert_condemned(&rig, &hwd_calls);
}

fn pattern(kind: PatternKind, core: CoreSelector, minutes: u32) -> PlannedPattern {
    PlannedPattern {
        kind,
        core,
        minutes,
        period_ms: None,
    }
}

/// Four cores of two logical CPUs each, expanded with four core knobs.
fn expanded(patterns: Vec<PlannedPattern>) -> Vec<BenchRun> {
    let cores: Vec<_> = (0..4)
        .map(|index| PhysicalCore {
            index,
            logical_cpus: vec![index, index + 8],
            package: 0,
            core_id: index,
            l3_id: None,
        })
        .collect();
    let test = PhaseTest {
        mode: TestMode::IdleOnly,
        patterns,
    };
    expand(&test, "co", &Sampling::default(), 4, &cores, true)
}

fn cpus(runs: &[BenchRun]) -> Vec<Option<u32>> {
    runs.iter().map(|r| r.cpu).collect()
}

#[test]
fn each_core_expands() {
    for core in [CoreSelector::Each, CoreSelector::All] {
        let runs = expanded(vec![pattern(PatternKind::CpuSingleCoreLight, core, 3)]);
        assert_eq!(cpus(&runs), [Some(0), Some(1), Some(2), Some(3)]);
        for run in &runs {
            assert_eq!(run.phase_id, "co");
            assert_eq!(run.kind, PatternKind::CpuSingleCoreLight);
            assert_eq!(run.duration, Duration::from_secs(180));
            assert_eq!(run.sampling, Duration::from_secs(2));
            assert!(run.load);
        }
    }
}

#[test]
fn one_out_of_range_skipped() {
    let runs = expanded(vec![
        pattern(PatternKind::CpuSingleCoreHeavy, CoreSelector::One(9), 1),
        pattern(PatternKind::CpuSingleCoreHeavy, CoreSelector::One(2), 1),
    ]);
    assert_eq!(cpus(&runs), [Some(2)]);
}

#[test]
fn all_core_has_no_cpu() {
    let runs = expanded(vec![
        pattern(PatternKind::CpuAllCoreHeavy, CoreSelector::Each, 1),
        pattern(PatternKind::Idle, CoreSelector::One(9), 1),
    ]);
    assert_eq!(cpus(&runs), [None, None]);
}

/// [`with_trial`] of -5 on `core0` whose phase has `patterns`.
fn trial_over(seq: u64, mode: TestMode, patterns: Vec<PlannedPattern>) -> Session {
    let mut session = with_trial(seq, &[(C0, -5)]);
    session.test_mode = mode;
    let test = &mut session.plan.as_mut().unwrap().phases[0].test;
    test.mode = mode;
    test.patterns = patterns;
    session
}

fn two_patterns() -> Vec<PlannedPattern> {
    vec![
        pattern(PatternKind::Idle, CoreSelector::All, 1),
        pattern(PatternKind::CpuAllCoreHeavy, CoreSelector::All, 1),
    ]
}

/// A waiting trial with the idle gate of a user the test controls.
struct Away {
    rig: Rig,
    hwd: SimHwd,
    calls: Arc<CountingHwd>,
    user: Arc<FakeActivity>,
    awake: Arc<FakeAwake>,
}

impl Away {
    async fn new(user: Activity, mode: TestMode, patterns: Vec<PlannedPattern>) -> Self {
        let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
        let seq = goal_set(&hwd).await;
        rig.store()
            .save_session(&trial_over(seq, mode, patterns))
            .unwrap();
        let calls = counting(&hwd);
        Self {
            rig,
            hwd,
            calls,
            user: Arc::new(FakeActivity::new(user)),
            awake: Arc::new(FakeAwake::default()),
        }
    }

    fn spawn(&self, bench: ScriptedBench) -> ExecHarness {
        self.rig.spawn(Parts {
            hwd: self.calls.clone(),
            bench: Box::new(bench),
            gate: Some(IdleGate::new(self.user.clone(), self.awake.clone())),
            ..self.rig.parts(&self.hwd)
        })
    }
}

const AWAY: Activity = Activity::Idle { since_unix_ms: 1 };

#[tokio::test]
async fn safety_real_idle_co_away_remains_allowed() {
    let away = Away::new(AWAY, TestMode::IdleOnly, two_patterns()).await;
    away.calls.pretend_real_hardware();
    let mut h = away.spawn(ScriptedBench::new(Vec::new()));
    until_planned(&mut h).await;
    // What the kept value gains is measured next, with a candidate of its own
    // that is not kept.
    assert_eq!(away.calls.count("promote"), 1);
    let knobs = away.hwd.hwd.lock().await.knobs();
    let kept = knobs.iter().find(|k| k.spec.id == knob()).unwrap().lkg;
    assert_eq!(kept, -5);
}

#[tokio::test]
async fn safety_real_idle_ryzen_boost_up_is_blocked() {
    let away = Away::new(AWAY, TestMode::IdleOnly, two_patterns()).await;
    let mut session = away.rig.session();
    session.trial.as_mut().unwrap().changes = changes(&[("cpu.boost_limit_mhz", 25)]);
    session.plan.as_mut().unwrap().phases[0].knobs = vec![id("cpu.boost_limit_mhz")];
    away.rig.store().save_session(&session).unwrap();
    away.calls.pretend_real_hardware();
    away.calls.pretend_ryzen_boost();
    let mut h = away.spawn(ScriptedBench::new(Vec::new()));
    until_planned(&mut h).await;
    assert_eq!(away.calls.count("apply_candidate"), 0);
    assert!(away.rig.model.requests().iter().any(|r| {
        r.messages
            .iter()
            .any(|m| m.content.contains("real_hardware_automatic_boost_increase"))
    }));
}

#[tokio::test]
async fn normal_use_runs_without_load() {
    let away = Away::new(Activity::Active, TestMode::NormalUse, two_patterns()).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    let runs = runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|r| !r.load));
    assert_eq!(away.awake.taken(), 0);
    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Passed)]);
}

#[tokio::test]
async fn idle_only_waits_before_apply() {
    let away = Away::new(Activity::Active, TestMode::IdleOnly, two_patterns()).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = away.spawn(bench);
    until_waiting(&mut h, WaitReason::NotIdle).await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(away.calls.count("apply_candidate"), 0);
    assert!(runs.lock().unwrap().is_empty());

    away.user.set(AWAY);
    until_planned(&mut h).await;

    assert_eq!(away.calls.count("apply_candidate"), 1);
    assert!(runs.lock().unwrap().iter().all(|r| r.load));
    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Passed)]);
}

#[tokio::test]
async fn a_failed_exam_written_during_the_idle_wait_keeps_the_candidate_off() {
    let away = Away::new(Activity::Active, TestMode::IdleOnly, two_patterns()).await;
    let mut h = away.spawn(ScriptedBench::new(Vec::new()));
    until_waiting(&mut h, WaitReason::NotIdle).await;
    // By hand the model failed the exam while the trial waited for the user
    // to go away.
    let cfg = crate::executor::config();
    away.rig
        .store()
        .record_qualification(
            &cfg.provider,
            &cfg.model,
            false,
            true,
            "by hand",
            START_MS + 1,
        )
        .unwrap();

    away.user.set(AWAY);
    until_waiting(&mut h, WaitReason::ModelNotQualified).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(away.calls.count("apply_candidate"), 0);
    assert!(away.rig.session().trial.is_none());
    assert_eq!(away.rig.requests(), 0);
}

#[tokio::test]
async fn factory_reset_during_the_idle_wait_is_seen_before_applying() {
    let away = Away::new(Activity::Active, TestMode::IdleOnly, two_patterns()).await;
    let mut h = away.spawn(ScriptedBench::new(Vec::new()));
    until_waiting(&mut h, WaitReason::NotIdle).await;
    away.hwd.hwd.lock().await.factory_reset().unwrap();

    away.user.set(AWAY);
    until_stopped(&mut h).await;

    assert_eq!(away.calls.count("apply_candidate"), 0);
    assert!(away.rig.session().factory_reset_seen);
}

#[tokio::test]
async fn user_return_between_patterns_reverts() {
    let away = Away::new(AWAY, TestMode::IdleOnly, two_patterns()).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    // The user comes back once the first run is over, while the daemon is
    // asked what happened during it.
    let ran = Arc::new(AtomicBool::new(false));
    let first = AtomicBool::new(true);
    let flag = ran.clone();
    bench.on_run(Box::new(move |_| {
        flag.store(first.swap(false, Ordering::SeqCst), Ordering::SeqCst);
    }));
    let user = away.user.clone();
    away.calls.on_call(
        "events_since",
        Box::new(move || {
            if ran.swap(false, Ordering::SeqCst) {
                user.set(Activity::Active);
            }
        }),
    );
    let mut h = away.spawn(bench);
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::NotIdle) && runs.lock().unwrap().len() == 1
    })
    .await;

    assert!(!away.hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Interrupted)]);
    assert_eq!(away.rig.requests(), 0);
    assert_eq!(away.rig.session().trial.unwrap().interruptions, 1);
    assert_eq!(away.awake.held(), 0);

    away.user.set(AWAY);
    until_planned(&mut h).await;

    assert_eq!(away.calls.count("apply_candidate"), 2);
    assert_eq!(runs.lock().unwrap().len(), 3);
    assert_eq!(
        outcomes(&away.rig),
        [(-5, TrialOutcome::Interrupted), (-5, TrialOutcome::Passed)]
    );
}

#[tokio::test]
async fn three_interruptions_drop_trial_and_consult() {
    let away = Away::new(AWAY, TestMode::IdleOnly, two_patterns()).await;
    let back = || {
        Ok(Observation {
            interrupted: Some(Interrupt::UserReturned),
            ..clean_observation(&any_run())
        })
    };
    let mut h = away.spawn(ScriptedBench::new(vec![back(), back(), back()]));
    until_planned(&mut h).await;

    assert_eq!(away.calls.count("apply_candidate"), 3);
    assert_eq!(away.calls.count("promote"), 0);
    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Interrupted); 3]);
    assert_eq!(away.rig.consults()[0].reasons, [ConsultReason::Interrupted]);
    assert_eq!(away.rig.session().trial, None);
    // One hold for each attempt, none of them left over.
    assert_eq!((away.awake.taken(), away.awake.held()), (3, 0));
}

#[tokio::test]
async fn empty_expansion_never_promotes() {
    let missing = pattern(PatternKind::CpuSingleCoreLight, CoreSelector::One(9), 1);
    let away = Away::new(AWAY, TestMode::NormalUse, vec![missing]).await;
    let mut h = away.spawn(ScriptedBench::new(Vec::new()));
    until_planned(&mut h).await;

    let core = away.hwd.hwd.lock().await;
    assert!(!core.status().candidate_active);
    assert_eq!(lkg(&core.knobs(), C0), 0);
    assert_eq!(away.calls.count("promote"), 0);
    assert!(outcomes(&away.rig).is_empty());
    assert!(
        away.rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

#[tokio::test]
async fn awake_lock_held_for_whole_trial() {
    let away = Away::new(AWAY, TestMode::IdleOnly, two_patterns()).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut bench = ScriptedBench::new(Vec::new());
    let (list, lock) = (seen.clone(), away.awake.clone());
    bench.on_run(Box::new(move |_| {
        list.lock().unwrap().push(("run", lock.held()));
    }));
    let (list, lock) = (seen.clone(), away.awake.clone());
    away.calls.on_call(
        "promote",
        Box::new(move || list.lock().unwrap().push(("promote", lock.held()))),
    );
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert_eq!(
        *seen.lock().unwrap(),
        [("run", 1), ("run", 1), ("promote", 1)]
    );
    assert_eq!((away.awake.taken(), away.awake.held()), (1, 0));
}

#[tokio::test]
async fn a_failure_in_a_later_pattern_keeps_the_candidate_off() {
    let away = Away::new(AWAY, TestMode::NormalUse, two_patterns()).await;
    let clean = clean_observation(&any_run());
    let bench = ScriptedBench::new(vec![Ok(clean), Ok(machine_check())]);
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert_eq!(away.calls.count("promote"), 0);
    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Mce)]);
}

#[tokio::test]
async fn observation_is_one_run_for_the_whole_wait_whatever_the_patterns_of_the_phase() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let mut session = planned(seq, &[C0]);
    session.plan.as_mut().unwrap().phases[0].test.patterns = two_patterns();
    rig.store().save_session(&session).unwrap();
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    let runs = runs.lock().unwrap().clone();
    let observed: Vec<_> = runs
        .iter()
        .map(|r| (r.kind, r.load, r.duration.as_secs()))
        .collect();
    // The half hour until the consultation is one run, not one for each
    // pattern of the phase: nothing is tested, so there is no pattern.
    assert_eq!(observed, [(PatternKind::Idle, false, 1800)]);
    assert!(rig.clock.now_unix_ms() >= START_MS + 30 * 60_000);
}

/// The failures are needed to judge the decision, so a question that could
/// not be judged is not paid for.
#[tokio::test]
async fn unreadable_failures_are_noticed_before_the_model_is_asked() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let session = Session {
        pending_reasons: vec![ConsultReason::PhaseStart],
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    rusqlite::Connection::open(rig.db())
        .unwrap()
        .execute(
            "INSERT INTO trials (at_ms, goal, knob, value, outcome) VALUES (0, 'x', 'x', 0, 'x')",
            [],
        )
        .unwrap();
    assert!(rig.store().failure_points().is_err());
    let mut h = rig.spawn(rig.parts(&hwd));

    until_waiting(&mut h, WaitReason::BenchFailed).await;

    assert_eq!(rig.requests(), 0);
}

#[tokio::test]
async fn refusal_the_status_does_not_show_is_waited_out() {
    for (error, why) in [
        (ApiError::MonitorOnly, WaitReason::HwdMonitorOnly),
        (ApiError::GuardTripped, WaitReason::HwdGuardTripped),
    ] {
        let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
        hwd_calls.set_refusing("apply_candidate", error);
        let times = Arc::new(Mutex::new(Vec::new()));
        let (list, clock) = (times.clone(), rig.clock.clone());
        hwd_calls.on_call(
            "apply_candidate",
            Box::new(move || list.lock().unwrap().push(clock.now_unix_ms())),
        );
        let mut h = rig.spawn(Parts {
            hwd: hwd_calls.clone(),
            ..rig.parts(&hwd)
        });
        until(&mut h, |_| times.lock().unwrap().len() >= 3).await;
        until_waiting(&mut h, why).await;

        let times = times.lock().unwrap().clone();
        assert!(times[1] - times[0] >= 30_000, "{times:?}");
        assert!(times[2] - times[1] >= 30_000, "{times:?}");
        assert!(rig.session().trial.is_some());
        assert_eq!(rig.requests(), 0);
    }
}

#[tokio::test]
async fn repeated_take_backs_stop_consulting_at_once() {
    let answers = std::iter::repeat_with(|| act(-5)).take(5).collect();
    let (rig, hwd, hwd_calls) = trial_to_run(consulting(answers)).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let core = hwd.hwd.clone();
    bench.on_run(Box::new(move |_| {
        let mut core = core.try_lock().expect("the daemon is free");
        // An observation has no candidate to take back.
        let _ = core.revert_to_lkg(RevertReason::HeartbeatLost);
    }));
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| rig.consults().len() >= 3).await;

    let consults = rig.consults();
    assert_eq!(consults[0].reasons, [ConsultReason::Interrupted]);
    assert_eq!(consults[1].reasons, [ConsultReason::Interrupted]);
    assert_eq!(consults[2].reasons, [ConsultReason::Scheduled]);
    assert!(consults[2].minutes_since_last_consult >= 30);
}

/// A bench whose log gets a machine check between the first run of a trial
/// and the second, where no run can see it. Every run takes a minute.
fn error_between_runs(
    rig: &Rig,
    hwd_calls: &CountingHwd,
    results: Vec<Result<Observation, BenchError>>,
) -> ScriptedBench {
    let mut bench = ScriptedBench::new(results);
    let log = bench.log();
    let ran = Arc::new(AtomicBool::new(false));
    let first = AtomicBool::new(true);
    let (flag, clock) = (ran.clone(), rig.clock.clone());
    bench.on_run(Box::new(move |_| {
        clock.advance(Duration::from_secs(60));
        flag.store(first.swap(false, Ordering::SeqCst), Ordering::SeqCst);
    }));
    let clock = rig.clock.clone();
    hwd_calls.on_call(
        "events_since",
        Box::new(move || {
            if ran.swap(false, Ordering::SeqCst) {
                log.lock().unwrap().push(logged_at(clock.now_unix_ms()));
            }
        }),
    );
    bench
}

fn logged_at(at_unix_ms: u64) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms,
        line: "mce".into(),
        cpu: Some(0),
    }
}

#[tokio::test]
async fn error_between_two_runs_prevents_promotion() {
    let away = Away::new(AWAY, TestMode::NormalUse, two_patterns()).await;
    let bench = error_between_runs(&away.rig, &away.calls, Vec::new());
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert_condemned(&away.rig, &away.calls);
    // The error was logged when the first run ended, and must not be found
    // again by whoever looks next.
    assert!(away.rig.session().last_check_ms > START_MS + 60_000);
    assert_eq!(away.calls.count("mark_failed"), 1);
    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Mce)]);
    assert!(
        away.rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

#[tokio::test]
async fn error_between_two_runs_condemns_when_the_user_returns() {
    let away = Away::new(AWAY, TestMode::NormalUse, two_patterns()).await;
    let back = Observation {
        interrupted: Some(Interrupt::UserReturned),
        ..clean_observation(&any_run())
    };
    let clean = clean_observation(&any_run());
    let bench = error_between_runs(&away.rig, &away.calls, vec![Ok(clean), Ok(back)]);
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert_condemned(&away.rig, &away.calls);
    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Mce)]);
}

#[tokio::test]
async fn unreadable_log_never_promotes() {
    let away = Away::new(AWAY, TestMode::NormalUse, two_patterns()).await;
    let mut bench = ScriptedBench::new(Vec::new());
    // Readable before the apply, not after the runs.
    bench.push_errors_since(Ok(Vec::new()));
    bench.push_errors_since(Err(BenchError::NeedsPeriod));
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert!(!away.hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(away.calls.count("apply_candidate"), 1);
    assert_eq!(away.calls.count("promote"), 0);
    assert!(outcomes(&away.rig).is_empty());
    assert_eq!(away.rig.session().trial, None);
    assert!(
        away.rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

/// An error no run reported, found as the attempt ends.
#[tokio::test]
async fn error_in_the_log_condemns_however_the_attempt_ends() {
    #[derive(Debug, Clone, Copy)]
    enum End {
        Stop,
        Close,
        TakenBack,
        BenchError,
    }
    for end in [End::Stop, End::Close, End::TakenBack, End::BenchError] {
        let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
        let results = match end {
            End::BenchError => vec![Err(BenchError::NeedsPeriod)],
            _ => Vec::new(),
        };
        let mut bench = ScriptedBench::new(results);
        let log = bench.log();
        let (core, clock) = (hwd.hwd.clone(), rig.clock.clone());
        let slot: StopSlot = Arc::default();
        let sender = slot.clone();
        let once = AtomicBool::new(false);
        bench.on_run(Box::new(move |_| {
            if once.swap(true, Ordering::SeqCst) {
                return;
            }
            log.lock().unwrap().push(logged_at(clock.now_unix_ms()));
            match end {
                End::Stop => {
                    let sender = sender.lock().unwrap();
                    sender.as_ref().unwrap().try_send(Command::Stop).unwrap();
                }
                // Dropping the only sender closes the channel.
                End::Close => drop(sender.lock().unwrap().take()),
                End::TakenBack => {
                    let mut core = core.try_lock().expect("the daemon is free");
                    core.revert_to_lkg(RevertReason::HeartbeatLost).unwrap();
                }
                End::BenchError => {}
            }
        }));
        let mut h = rig.spawn(Parts {
            hwd: hwd_calls.clone(),
            bench: Box::new(bench),
            ..rig.parts(&hwd)
        });
        // The hook holds the only sender, so that it can close the channel.
        let spare = tokio::sync::mpsc::channel(1).0;
        *slot.lock().unwrap() = Some(std::mem::replace(&mut h.commands, spare));
        match end {
            End::Close => {
                let ended = tokio::time::timeout(Duration::from_secs(20), &mut h.task);
                ended.await.expect("the executor ends").unwrap();
            }
            End::Stop => {
                until_stopped(&mut h).await;
            }
            End::TakenBack | End::BenchError => {
                until_planned(&mut h).await;
            }
        }

        assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)], "ending: {end:?}");
        assert_condemned(&rig, &hwd_calls);
        assert!(!hwd.hwd.lock().await.status().candidate_active);
        slot.lock().unwrap().take();
    }
}

/// The first four cores of a computer whose daemon has eight core knobs.
async fn trial_with_four_cores(knob: &str) -> (Rig, Arc<CountingHwd>, ExecHarness, SimHwd) {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let mut session = with_trial(seq, &[(knob, -5)]);
    session.plan.as_mut().unwrap().phases[0].test.patterns = vec![pattern(
        PatternKind::CpuSingleCoreLight,
        CoreSelector::Each,
        1,
    )];
    rig.store().save_session(&session).unwrap();
    let hwd_calls = counting(&hwd);
    let h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        cores: cores().into_iter().take(4).collect(),
        ..rig.parts(&hwd)
    });
    (rig, hwd_calls, h, hwd)
}

#[tokio::test]
async fn a_core_that_gets_no_run_is_not_promoted() {
    let (rig, hwd_calls, mut h, _hwd) = trial_with_four_cores("cpu.co.core5").await;
    until_planned(&mut h).await;

    assert_eq!(hwd_calls.count("apply_candidate"), 0);
    assert_eq!(hwd_calls.count("promote"), 0);
    assert!(outcomes(&rig).is_empty());
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

#[tokio::test]
async fn cores_that_are_there_are_still_tried() {
    let (rig, hwd_calls, mut h, _hwd) = trial_with_four_cores(C1).await;
    until_planned(&mut h).await;

    assert_eq!(hwd_calls.count("promote"), 1);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Passed)]);
}

/// What the log held up to the last look says nothing about the candidate.
#[tokio::test]
async fn error_already_looked_at_is_not_held_against_the_candidate() {
    let away = Away::new(AWAY, TestMode::NormalUse, two_patterns()).await;
    away.rig.clock.advance(Duration::from_secs(60));
    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(logged_at(START_MS - 1));
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert_eq!(outcomes(&away.rig), [(-5, TrialOutcome::Passed)]);
}

/// Nothing is applied, nothing is blamed and the model hears of it.
fn assert_not_applied(away: &Away) {
    assert_eq!(away.calls.count("apply_candidate"), 0);
    assert!(outcomes(&away.rig).is_empty());
    assert_eq!(away.rig.session().trial, None);
    assert!(
        away.rig.consults()[0]
            .reasons
            .contains(&ConsultReason::ErrorEvent)
    );
}

#[tokio::test]
async fn error_since_the_last_look_keeps_the_candidate_off() {
    let away = Away::new(AWAY, TestMode::NormalUse, two_patterns()).await;
    away.rig.clock.advance(Duration::from_secs(60));
    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(logged_at(START_MS + 1));
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert_not_applied(&away);
    assert!(away.rig.session().last_check_ms > START_MS + 1);
}

#[tokio::test]
async fn unreadable_log_before_the_apply_keeps_the_candidate_off() {
    let away = Away::new(AWAY, TestMode::NormalUse, two_patterns()).await;
    let mut bench = ScriptedBench::new(Vec::new());
    bench.push_errors_since(Err(BenchError::NeedsPeriod));
    let mut h = away.spawn(bench);
    until_planned(&mut h).await;

    assert_not_applied(&away);
}

/// A brain that ended while -5 was on the hardware, with a machine check
/// logged since. `on_hardware` says whether the daemon still has it.
async fn left_in_mid_trial(on_hardware: bool) -> (Rig, SimHwd, Arc<CountingHwd>, ScriptedBench) {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let mut session = with_trial(seq, &[(C0, -5)]);
    if on_hardware {
        let client = SocketHwdClient::new(&hwd.socket);
        let id = client
            .apply_owned_candidate(change(-5), client.knobs().await.unwrap())
            .await
            .unwrap();
        session.trial.as_mut().unwrap().candidate_id = Some(id);
    }
    session.trial.as_mut().unwrap().applied_ms = Some(START_MS);
    rig.store().save_session(&session).unwrap();
    rig.clock.advance(Duration::from_secs(60));
    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(logged_at(START_MS + 1));
    let calls = counting(&hwd);
    (rig, hwd, calls, bench)
}

#[tokio::test]
async fn errors_of_an_unjudged_attempt_condemn_it_after_a_restart() {
    for on_hardware in [true, false] {
        let (rig, hwd, calls, bench) = left_in_mid_trial(on_hardware).await;
        let mut h = rig.spawn(Parts {
            hwd: calls.clone(),
            bench: Box::new(bench),
            ..rig.parts(&hwd)
        });
        until_planned(&mut h).await;

        assert_eq!(
            outcomes(&rig),
            [(-5, TrialOutcome::Mce)],
            "on hardware: {on_hardware}"
        );
        assert_eq!(calls.count("mark_failed"), usize::from(on_hardware));
        assert_eq!(calls.count("apply_candidate"), 0);
        assert!(!hwd.hwd.lock().await.status().candidate_active);
        assert!(
            rig.consults()[0]
                .reasons
                .contains(&ConsultReason::ErrorEvent)
        );
    }
}

#[tokio::test]
async fn judged_trial_keeps_its_owner_on_disk_before_failed_cleanup() {
    let (rig, hwd, calls, bench) = left_in_mid_trial(true).await;
    let id = rig.session().trial.unwrap().candidate_id.unwrap();
    let db = rig.db();
    calls.on_call(
        "mark_failed",
        Box::new(move || {
            let store = aituner_brain::HistoryStore::open(&db).unwrap();
            let session = store.load_session().unwrap().unwrap();
            assert_eq!(session.candidate_cleanup.unwrap().id, id);
            assert!(session.trial.is_none());
            assert_eq!(store.trials().unwrap().len(), 1);
        }),
    );
    calls.set_failing("mark_failed", true);
    calls.set_failing("revert", true);
    let mut h = rig.spawn(Parts {
        hwd: calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    h.task.abort();
    assert!(h.task.await.unwrap_err().is_cancelled());
    assert!(hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)]);

    let mut resumed = rig.spawn(rig.parts(&hwd));
    until_planned(&mut resumed).await;
    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)]);
}

#[tokio::test]
async fn crash_before_failed_cleanup_does_not_record_the_trial_twice() {
    let (rig, hwd, calls, bench) = left_in_mid_trial(true).await;
    calls.set_failing("mark_failed", true);
    let mut h = rig.spawn(Parts {
        hwd: calls,
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    h.task.abort();
    assert!(h.task.await.unwrap_err().is_cancelled());
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)]);

    let hwd = restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    until_planned(&mut h).await;
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Mce)]);
    assert!(rig.consults()[0].reasons.contains(&ConsultReason::Crash));
}

#[tokio::test]
async fn a_crash_stays_the_only_record_of_its_trial() {
    let (rig, hwd, _, bench) = left_in_mid_trial(true).await;
    let hwd = restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await;
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Crashed)]);
}

/// A candidate taken back clean leaves nothing to look up later.
#[tokio::test]
async fn closing_forgets_when_the_candidate_was_applied() {
    let (rig, hwd, hwd_calls) = trial_to_run(consulting(Vec::new())).await;
    let mut bench = ScriptedBench::new(Vec::new());
    let slot: StopSlot = Arc::default();
    let sender = slot.clone();
    bench.on_run(Box::new(move |_| drop(sender.lock().unwrap().take())));
    let mut h = rig.spawn(Parts {
        hwd: hwd_calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    let spare = tokio::sync::mpsc::channel(1).0;
    *slot.lock().unwrap() = Some(std::mem::replace(&mut h.commands, spare));
    let ended = tokio::time::timeout(Duration::from_secs(20), &mut h.task);
    ended.await.expect("the executor ends").unwrap();

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(rig.session().trial.unwrap().applied_ms, None);
}

/// A daemon with `cpu.co.core3` kept at `-10`, a pending `IdleOnly` trial on
/// `core0`, an idle user with `BrokenAwake`, and an MCE on CPU 3 in the log.
async fn broken_awake_setup(phase_index: usize) -> (Rig, SimHwd, ScriptedBench) {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    goal_set(&hwd).await;
    {
        let mut core = hwd.hwd.lock().await;
        for value in [-5, -10] {
            let change = KnobChange {
                knob: id("cpu.co.core3"),
                value,
            };
            core.apply_candidate(&[change], Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }
    }
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut session = with_trial(seq, &[(C0, -5)]);
    session.phase_index = phase_index;
    session.test_mode = TestMode::IdleOnly;
    rig.store().save_session(&session).unwrap();

    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(mce(3));
    (rig, hwd, bench)
}

fn parts_with_broken_awake(rig: &Rig, hwd: &SimHwd, bench: ScriptedBench) -> Parts {
    let user = Arc::new(FakeActivity::new(AWAY));
    Parts {
        bench: Box::new(bench),
        gate: Some(IdleGate::new(user, Arc::new(BrokenAwake))),
        ..rig.parts(hwd)
    }
}

#[tokio::test]
async fn monitoring_pending_trial_with_broken_awake_still_steps_back_mce() {
    let (rig, hwd, bench) = broken_awake_setup(1).await;
    let mut h = rig.spawn(parts_with_broken_awake(&rig, &hwd, bench));
    until(&mut h, |_| !rig.consults().is_empty()).await;

    let knobs = hwd.hwd.lock().await.knobs();
    assert_eq!(lkg(&knobs, "cpu.co.core3"), -9);
    assert_eq!(
        outcomes(&rig),
        [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)]
    );
    assert!(
        rig.consults()[0]
            .reasons
            .contains(&ConsultReason::Monitoring)
    );
    assert!(rig.session().trial.is_none());
    assert_eq!(hwd.sim.value(&id(C0)), 0);
}

#[tokio::test]
async fn non_monitoring_pending_trial_with_broken_awake_does_not_monitor_check() {
    let (rig, hwd, bench) = broken_awake_setup(0).await;
    let mut h = rig.spawn(parts_with_broken_awake(&rig, &hwd, bench));
    until_waiting(&mut h, WaitReason::BenchFailed).await;
    until(&mut h, |_| rig.clock.now_unix_ms() > START_MS + 5 * 60_000).await;

    let knobs = hwd.hwd.lock().await.knobs();
    assert_eq!(lkg(&knobs, "cpu.co.core3"), -10);
    assert!(outcomes(&rig).is_empty());
    assert!(rig.consults().is_empty());
    assert!(rig.session().trial.is_some());
}
