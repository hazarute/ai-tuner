//! Watching the computer once every phase of the plan is done, and carrying
//! on after the brain was stopped.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{AiError, CompletionRequest, ConsultReason, Purpose, TrialOutcome};
use aituner_brain::{
    Clock, Command, HistoryStore, IdleGate, PendingTrial, Session, SocketHwdClient,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{Goal, KnobChange, KnobId, RevertReason, Stage, TestMode, WaitReason};

use crate::executor::{
    Parts, Rig, START, START_MS, good_model, outcomes, until, until_planned, until_stopped,
    until_waiting,
};
use crate::support::{
    CountingHwd, ExecHarness, FakeActivity, FakeAwake, ScriptedBench, SimHwd, SimHwdOptions,
    restart_sim_hwd,
};
use crate::trial::{act, consulting, goal_set, planned};

const C0: &str = "cpu.co.core0";
const C1: &str = "cpu.co.core1";
const C2: &str = "cpu.co.core2";
const C3: &str = "cpu.co.core3";

fn id(name: &str) -> KnobId {
    name.parse().unwrap()
}

fn mce_at(cpu: u32, at_unix_ms: u64) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms,
        line: "mce".into(),
        cpu: Some(cpu),
    }
}

pub(crate) fn mce(cpu: u32) -> KernelError {
    mce_at(cpu, START_MS)
}

async fn lkg(hwd: &SimHwd, name: &str) -> i32 {
    let knobs = hwd.hwd.lock().await.knobs();
    knobs.iter().find(|k| k.spec.id == id(name)).unwrap().lkg
}

/// The knob, value and outcome of every trial record.
fn records(rig: &Rig) -> Vec<(String, i32, TrialOutcome)> {
    let trials = rig.store().trials().unwrap();
    trials
        .iter()
        .map(|t| (t.knob.to_string(), t.value, t.outcome))
        .collect()
}

/// A daemon whose `lowered` knobs are kept at -10, and a plan over `knobs`
/// whose phase is done.
pub(crate) struct Watched {
    pub(crate) rig: Rig,
    pub(crate) hwd: SimHwd,
    pub(crate) calls: Arc<CountingHwd>,
    pub(crate) session: Session,
}

impl Watched {
    async fn new(model: FakeProvider, knobs: &[&str], lowered: &[&str]) -> Self {
        Self::on(Rig::new(model).await, knobs, lowered).await
    }

    pub(crate) async fn on((rig, hwd): (Rig, SimHwd), knobs: &[&str], lowered: &[&str]) -> Self {
        goal_set(&hwd).await;
        let seq = {
            let mut core = hwd.hwd.lock().await;
            for knob in lowered {
                for value in [-5, -10] {
                    let change = KnobChange {
                        knob: id(knob),
                        value,
                    };
                    core.apply_candidate(&[change], Instant::now()).unwrap();
                    core.promote_candidate(Instant::now()).unwrap();
                }
            }
            core.status().last_event_seq
        };
        let session = Session {
            phase_index: 1,
            stage: Stage::Monitoring,
            ..planned(seq, knobs)
        };
        let calls = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
            &hwd.socket,
        ))));
        Self {
            rig,
            hwd,
            calls,
            session,
        }
    }

    fn parts(&self, bench: ScriptedBench) -> Parts {
        Parts {
            hwd: self.calls.clone(),
            bench: Box::new(bench),
            ..self.rig.parts(&self.hwd)
        }
    }

    fn spawn_parts(&self, parts: Parts) -> ExecHarness {
        self.rig.store().save_session(&self.session).unwrap();
        self.rig.spawn(parts)
    }

    pub(crate) fn spawn(&self, bench: ScriptedBench) -> ExecHarness {
        self.spawn_parts(self.parts(bench))
    }
}

/// A bench whose log answers the next looks with `answers`.
pub(crate) fn finding(answers: Vec<Vec<KernelError>>) -> ScriptedBench {
    let mut bench = ScriptedBench::new(Vec::new());
    for found in answers {
        bench.push_errors_since(Ok(found));
    }
    bench
}

#[tokio::test]
async fn monitoring_mce_steps_back_then_consults() {
    let w = Watched::new(consulting(Vec::new()), &[C0, C2], &[C2]).await;
    // Logical CPU 10 is the second thread of core 2.
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |s| {
        s.stage == Stage::Monitoring && !w.rig.consults().is_empty()
    })
    .await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(
        records(&w.rig),
        [
            (C2.to_string(), -10, TrialOutcome::Mce),
            (C2.to_string(), -9, TrialOutcome::SteppedBack),
        ]
    );
    let consult = &w.rig.consults()[0];
    assert_eq!(consult.reasons, [ConsultReason::Monitoring]);
    assert!(consult.phase.is_none() && consult.monitoring);
    assert_eq!(consult.allowed_knobs, [id(C0), id(C2)]);
}

#[tokio::test]
async fn step_back_does_not_blame_lkg_promoted_between_reads() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    let core = w.hwd.hwd.clone();
    let reads = AtomicUsize::new(0);
    w.calls.on_call(
        "knobs",
        Box::new(move || {
            if reads.fetch_add(1, Ordering::SeqCst) != 1 {
                return;
            }
            let mut core = core.try_lock().expect("daemon is idle");
            core.apply_candidate(
                &[KnobChange {
                    knob: id(C2),
                    value: -5,
                }],
                Instant::now(),
            )
            .unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }),
    );
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(lkg(&w.hwd, C2).await, -5);
    // The value kept when the error was found is on record; the newer one is
    // neither blamed nor written over.
    assert_eq!(records(&w.rig), [(C2.to_string(), -10, TrialOutcome::Mce)]);
    assert_eq!(w.calls.count("apply_candidate"), 0);
}

#[tokio::test]
async fn step_back_does_not_overwrite_a_concurrently_promoted_lkg() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    let core = w.hwd.hwd.clone();
    w.calls.on_call(
        "apply_candidate",
        Box::new(move || {
            let mut core = core.try_lock().expect("daemon is idle");
            core.apply_candidate(
                &[KnobChange {
                    knob: id(C2),
                    value: -5,
                }],
                Instant::now(),
            )
            .unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }),
    );
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;
    assert_eq!(lkg(&w.hwd, C2).await, -5);
    assert_eq!(outcomes(&w.rig), [(-10, TrialOutcome::Mce)]);
}

#[tokio::test]
async fn monitoring_step_back_works_without_llm() {
    let w = Watched::new(consulting(Vec::new()), &[C1, C2], &[C1, C2]).await;
    let mut parts = w.parts(finding(vec![vec![mce(1)], vec![mce(2)]]));
    parts.cfg.monthly_budget_usd = Some(0.0);
    let mut h = w.spawn_parts(parts);
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::BudgetExhausted) && outcomes(&w.rig).len() == 4
    })
    .await;

    assert_eq!((lkg(&w.hwd, C1).await, lkg(&w.hwd, C2).await), (-9, -9));
    assert_eq!(w.rig.requests(), 0);
    assert_eq!(w.rig.session().pending_reasons, [ConsultReason::Monitoring]);
}

#[tokio::test]
async fn step_back_only_below_factory_and_once_per_check() {
    let w = Watched::new(consulting(Vec::new()), &[C0], &[]).await;
    let mut h = w.spawn(finding(vec![vec![mce(0)]]));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::Monitoring]);
    assert_eq!(w.calls.count("apply_candidate"), 0);
    assert!(outcomes(&w.rig).is_empty());
    h.close().await;

    let w = Watched::new(consulting(Vec::new()), &[C0], &[C0]).await;
    // Three lines of the log, from both threads of one core.
    let mut h = w.spawn(finding(vec![vec![mce(0), mce(8), mce(0)]]));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;
    assert_eq!(w.calls.count("apply_candidate"), 1);
    assert_eq!(lkg(&w.hwd, C0).await, -9);
}

impl Watched {
    /// Makes the daemon remember `value` of `knob` as a failure, as an
    /// earlier candidate that failed would have.
    async fn daemon_remembers_failure(&mut self, knob: &str, value: i32) {
        let mut core = self.hwd.hwd.lock().await;
        let change = KnobChange {
            knob: id(knob),
            value,
        };
        core.apply_candidate(&[change], Instant::now()).unwrap();
        core.mark_candidate_failed(String::new()).unwrap();
        self.session.last_event_seq = Some(core.status().last_event_seq);
    }
}

#[tokio::test]
async fn a_step_back_inside_the_daemons_margin_goes_to_the_edge_of_it() {
    let mut w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    // The kept -10 sits next to a failure at -11: the daemon wants three
    // steps from it, so -9 is refused and -8 is the nearest it accepts.
    w.daemon_remembers_failure(C2, -11).await;
    let mut parts = w.parts(finding(vec![vec![mce(10)]]));
    parts.cfg.monthly_budget_usd = Some(0.0);
    let mut h = w.spawn_parts(parts);
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::BudgetExhausted) && outcomes(&w.rig).len() == 2
    })
    .await;

    assert_eq!(w.rig.requests(), 0);
    assert_eq!(lkg(&w.hwd, C2).await, -8);
    assert!(!w.hwd.hwd.lock().await.status().candidate_active);
    // The kept value is recorded as failed once, however many tries it took.
    assert_eq!(
        records(&w.rig),
        [
            (C2.to_string(), -10, TrialOutcome::Mce),
            (C2.to_string(), -8, TrialOutcome::SteppedBack),
        ]
    );
}

#[tokio::test]
async fn margin_retry_does_not_overwrite_a_concurrently_promoted_lkg() {
    let mut w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    w.daemon_remembers_failure(C2, -11).await;
    let core = w.hwd.hwd.clone();
    let first = AtomicBool::new(true);
    w.calls.on_call(
        "apply_candidate",
        Box::new(move || {
            if first.swap(false, Ordering::SeqCst) {
                return;
            }
            let mut core = core.try_lock().expect("daemon is idle");
            core.apply_candidate(
                &[KnobChange {
                    knob: id(C2),
                    value: -5,
                }],
                Instant::now(),
            )
            .unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }),
    );
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;
    assert_eq!(lkg(&w.hwd, C2).await, -5);
    assert_eq!(outcomes(&w.rig), [(-10, TrialOutcome::Mce)]);
}

/// A machine check at a kept value that the model was not told about yet
/// must still be read after the user changes the goal and a new plan comes.
#[tokio::test]
async fn an_error_at_a_kept_value_survives_a_goal_change() {
    let mut w = Watched::new(FakeProvider::responder(good_model), &[C2], &[C2]).await;
    w.session.last_check_ms = START_MS - 60_000;
    let bench = ScriptedBench::new(Vec::new());
    bench
        .log()
        .lock()
        .unwrap()
        .push(mce_at(10, START_MS - 30_000));
    let mut h = w.spawn(bench);
    h.send(Command::Start {
        goal: Goal::CoolPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    until(&mut h, |s| {
        s.stage == Stage::Monitoring
            && records(&w.rig)
                .iter()
                .any(|r| r.2 == TrialOutcome::SteppedBack)
    })
    .await;

    let c2 = C2.to_string();
    let c2_records: Vec<_> = records(&w.rig).into_iter().filter(|r| r.0 == c2).collect();
    assert_eq!(c2_records[0], (c2.clone(), -10, TrialOutcome::Mce));
    assert_eq!(c2_records[1].2, TrialOutcome::SteppedBack);
}

#[tokio::test]
async fn a_step_back_that_cannot_be_kept_is_taken_back() {
    let w = Watched::new(consulting(Vec::new()), &[C0], &[C0]).await;
    w.calls.set_failing("promote", true);
    let mut h = w.spawn(finding(vec![vec![mce(0)]]));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert!(!w.hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(lkg(&w.hwd, C0).await, -10);
    assert_eq!(outcomes(&w.rig), [(-10, TrialOutcome::Mce)]);
}

#[tokio::test]
async fn monitoring_consult_trial_runs() {
    let w = Watched::new(consulting(vec![act(-5)]), &[C0], &[C0]).await;
    let mut h = w.spawn(finding(vec![vec![mce(0)]]));
    until(&mut h, |_| w.rig.consults().len() >= 2).await;

    assert_eq!(lkg(&w.hwd, C0).await, -5);
    assert_eq!(
        outcomes(&w.rig),
        [
            (-10, TrialOutcome::Mce),
            (-9, TrialOutcome::SteppedBack),
            (-5, TrialOutcome::Passed),
        ]
    );
    assert_eq!(w.rig.consults()[1].reasons, [ConsultReason::TrialPassed]);
}

#[tokio::test]
async fn unclean_boot_at_lkg_consults_in_monitoring() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;
    let before = rig.consults().len();

    let _hwd = restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await;
    until(&mut h, |_| rig.consults().len() > before).await;

    let consult = &rig.consults()[before];
    assert!(consult.reasons.contains(&ConsultReason::Crash));
    assert!(consult.monitoring);
}

#[tokio::test]
async fn a_time_the_model_asked_for_is_a_reason_while_monitoring() {
    for errors in [false, true] {
        let mut w = Watched::new(consulting(Vec::new()), &[C0], &[C0]).await;
        w.session.next_consult_minutes = Some(5);
        let found = if errors { vec![mce(0)] } else { Vec::new() };
        let mut h = w.spawn(finding(vec![found]));
        until(&mut h, |_| !w.rig.consults().is_empty()).await;

        let consult = &w.rig.consults()[0];
        let (reason, value) = match errors {
            true => (ConsultReason::Monitoring, -9),
            false => (ConsultReason::Scheduled, -10),
        };
        assert_eq!(consult.reasons, [reason]);
        assert_eq!(consult.minutes_since_last_consult, 5);
        assert_eq!(lkg(&w.hwd, C0).await, value);
    }
}

/// A model that cannot be reached for a decision while `down`, and the times
/// it was asked for one.
fn unreachable_while(
    down: Arc<AtomicBool>,
    error: AiError,
    clock: Arc<Mutex<Option<Arc<aituner_brain::ManualClock>>>>,
    asked: Arc<Mutex<Vec<u64>>>,
) -> FakeProvider {
    FakeProvider::responder(move |request: &CompletionRequest| {
        if request.purpose == Purpose::Decision && down.load(Ordering::SeqCst) {
            if let Some(clock) = &*clock.lock().unwrap() {
                asked.lock().unwrap().push(clock.now_unix_ms());
            }
            return Err(error.clone());
        }
        good_model(request)
    })
}

#[tokio::test]
async fn a_failing_model_is_not_asked_at_every_check() {
    let clock = Arc::new(Mutex::new(None));
    let asked: Arc<Mutex<Vec<u64>>> = Arc::default();
    let model = unreachable_while(
        Arc::new(AtomicBool::new(true)),
        AiError::Unreachable("down".into()),
        clock.clone(),
        asked.clone(),
    );
    let mut w = Watched::new(model, &[C0], &[C0]).await;
    w.session.pending_reasons = vec![ConsultReason::Scheduled];
    *clock.lock().unwrap() = Some(w.rig.clock.clone());
    let mut parts = w.parts(finding(vec![Vec::new(), vec![mce(0)]]));
    parts.cfg.no_connection_retry = Duration::from_secs(5 * 3600);
    let mut h = w.spawn_parts(parts);
    until(&mut h, |_| asked.lock().unwrap().len() >= 2).await;

    let asked = asked.lock().unwrap().clone();
    assert!(asked[1] - asked[0] >= 5 * 3_600_000, "{asked:?}");
    // The checks went on in between.
    assert_eq!(lkg(&w.hwd, C0).await, -9);
}

#[tokio::test]
async fn a_refusing_provider_is_left_alone_while_monitoring_goes_on() {
    let asked: Arc<Mutex<Vec<u64>>> = Arc::default();
    let refused = AiError::Http {
        status: 402,
        body: "pay".into(),
    };
    let model = unreachable_while(
        Arc::new(AtomicBool::new(true)),
        refused,
        Arc::default(),
        asked,
    );
    let mut w = Watched::new(model, &[C0], &[C0]).await;
    w.session.pending_reasons = vec![ConsultReason::Scheduled];
    let looks = vec![Vec::new(), Vec::new(), Vec::new(), vec![mce(0)]];
    let mut h = w.spawn(finding(looks));
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ProviderRefused) && outcomes(&w.rig).len() == 2
    })
    .await;
    assert_eq!(w.rig.requests(), 1);

    h.send(START).await;

    until(&mut h, |_| w.rig.requests() == 2).await;
}

/// Puts `value` of `knob` on the hardware as somebody other than the brain
/// does.
async fn manual_candidate(hwd: &SimHwd, knob: &str, value: i32) {
    let change = KnobChange {
        knob: id(knob),
        value,
    };
    let mut core = hwd.hwd.lock().await;
    core.apply_candidate(&[change], Instant::now()).unwrap();
}

async fn take_off_manual_candidate(hwd: &SimHwd) {
    let mut core = hwd.hwd.lock().await;
    core.revert_to_lkg(RevertReason::Requested).unwrap();
}

/// The records of a step back of core 2 from -10 that was taken once.
fn stepped_back_once() -> [(String, i32, TrialOutcome); 2] {
    [
        (C2.to_string(), -10, TrialOutcome::Mce),
        (C2.to_string(), -9, TrialOutcome::SteppedBack),
    ]
}

#[tokio::test]
async fn a_step_back_waits_for_a_candidate_of_somebody_else() {
    let w = Watched::new(consulting(Vec::new()), &[C0, C2], &[C2]).await;
    manual_candidate(&w.hwd, C0, -5).await;
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::CandidateActive) || !w.rig.consults().is_empty()
    })
    .await;
    let began = w.rig.clock.now_unix_ms();
    until(&mut h, |_| {
        w.rig.clock.now_unix_ms() > began + 3 * 3_600_000
    })
    .await;

    // Recorded once, and nothing of the other's is written over.
    assert_eq!(records(&w.rig), [(C2.to_string(), -10, TrialOutcome::Mce)]);
    assert_eq!(h.status.borrow().waiting, Some(WaitReason::CandidateActive));
    assert_eq!(w.calls.count("apply_candidate"), 0);
    assert!(w.hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(w.hwd.sim.value(&id(C0)), -5);
    assert!(w.rig.consults().is_empty());

    take_off_manual_candidate(&w.hwd).await;
    until(&mut h, |_| records(&w.rig).len() == 2).await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(records(&w.rig), stepped_back_once());
}

/// An unstable value keeps raising machine checks while its step back waits:
/// it is owed once and recorded once, not once for every look.
#[tokio::test]
async fn errors_that_go_on_during_a_wait_owe_one_step_back() {
    let w = Watched::new(consulting(Vec::new()), &[C0, C2], &[C2]).await;
    manual_candidate(&w.hwd, C0, -5).await;
    let bench = ScriptedBench::new(Vec::new());
    let (log, clock) = (bench.log(), w.rig.clock.clone());
    let failing = Arc::new(AtomicBool::new(true));
    let goes_on = failing.clone();
    // A new line in the log at every round, stamped past the mark of the
    // look before it.
    w.calls.on_call(
        "status",
        Box::new(move || {
            if goes_on.load(Ordering::SeqCst) {
                log.lock()
                    .unwrap()
                    .push(mce_at(10, clock.now_unix_ms() + 1));
            }
        }),
    );
    let mut h = w.spawn(bench);
    until(&mut h, |_| {
        w.rig.clock.now_unix_ms() > START_MS + 3_600_000 + 600_000
    })
    .await;

    assert_eq!(records(&w.rig), [(C2.to_string(), -10, TrialOutcome::Mce)]);
    assert_eq!(w.rig.session().owed_step_backs.len(), 1);

    failing.store(false, Ordering::SeqCst);
    take_off_manual_candidate(&w.hwd).await;
    until(&mut h, |_| records(&w.rig).len() == 2).await;
    assert_eq!(records(&w.rig), stepped_back_once());
}

#[tokio::test]
async fn a_step_back_still_owed_is_taken_by_the_next_brain() {
    let w = Watched::new(consulting(Vec::new()), &[C0, C2], &[C2]).await;
    manual_candidate(&w.hwd, C0, -5).await;
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::CandidateActive) || !w.rig.consults().is_empty()
    })
    .await;
    h.close().await;
    take_off_manual_candidate(&w.hwd).await;

    // This one finds nothing in the log.
    let mut h = w.rig.spawn(w.parts(ScriptedBench::new(Vec::new())));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(records(&w.rig), stepped_back_once());
}

#[tokio::test]
async fn a_newer_kept_value_nearer_factory_ends_an_owed_step_back() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    manual_candidate(&w.hwd, C2, -5).await;
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::CandidateActive) || !w.rig.consults().is_empty()
    })
    .await;
    {
        let mut core = w.hwd.hwd.lock().await;
        core.promote_candidate(Instant::now()).unwrap();
    }
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(lkg(&w.hwd, C2).await, -5);
    assert_eq!(records(&w.rig), [(C2.to_string(), -10, TrialOutcome::Mce)]);
    assert_eq!(w.calls.count("apply_candidate"), 0);
    assert!(w.rig.session().owed_step_backs.is_empty());
}

/// Somebody kept a value even further from factory than the one that failed:
/// that does not end what is owed, and one change clears the failed value.
#[tokio::test]
async fn a_newer_kept_value_further_from_factory_is_still_stepped_back() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    manual_candidate(&w.hwd, C2, -15).await;
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |s| s.waiting == Some(WaitReason::CandidateActive)).await;
    {
        let mut core = w.hwd.hwd.lock().await;
        core.promote_candidate(Instant::now()).unwrap();
    }
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(records(&w.rig), stepped_back_once());
    assert_eq!(w.calls.count("apply_candidate"), 1);
}

/// The daemon stops answering right after the error was taken up, and a
/// value further from factory is kept before it answers again.
#[tokio::test]
async fn an_error_is_on_record_whatever_is_kept_before_the_step_back_is_tried() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    manual_candidate(&w.hwd, C2, -15).await;
    let calls = Arc::downgrade(&w.calls);
    let reads = AtomicUsize::new(0);
    w.calls.on_call(
        "knobs",
        Box::new(move || {
            if reads.fetch_add(1, Ordering::SeqCst) == 1 {
                calls.upgrade().unwrap().set_failing("knobs", true);
            }
        }),
    );
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    {
        let mut core = w.hwd.hwd.lock().await;
        core.promote_candidate(Instant::now()).unwrap();
    }
    w.calls.set_failing("knobs", false);
    let began = w.rig.clock.now_unix_ms();
    until(&mut h, |_| {
        records(&w.rig).len() == 2 || w.rig.clock.now_unix_ms() > began + 3 * 3_600_000
    })
    .await;

    assert_eq!(records(&w.rig), stepped_back_once());
    assert_eq!(lkg(&w.hwd, C2).await, -9);
}

/// A stop that arrives while the kept value is being read leaves the error on
/// record, and what is owed is taken after the next start.
#[tokio::test]
async fn an_error_is_on_record_when_a_stop_arrives_while_it_is_taken_up() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    let commands = h.commands.clone();
    let once = AtomicBool::new(false);
    w.calls.on_call(
        "knobs",
        Box::new(move || {
            if !once.swap(true, Ordering::SeqCst) {
                commands.try_send(Command::Stop).unwrap();
            }
        }),
    );
    until_stopped(&mut h).await;
    assert_eq!(records(&w.rig), [(C2.to_string(), -10, TrialOutcome::Mce)]);
    manual_candidate(&w.hwd, C2, -15).await;
    {
        let mut core = w.hwd.hwd.lock().await;
        core.promote_candidate(Instant::now()).unwrap();
    }

    h.send(Command::Start {
        goal: Goal::CoolQuiet,
        test_mode: TestMode::NormalUse,
    })
    .await;
    until(&mut h, |_| records(&w.rig).len() == 2).await;

    assert_eq!(records(&w.rig), stepped_back_once());
    assert_eq!(lkg(&w.hwd, C2).await, -9);
}

#[tokio::test]
async fn a_step_back_is_tried_again_after_the_daemon_could_not_apply_it() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    w.calls.set_failing("apply_candidate", true);
    let tries: Arc<Mutex<Vec<u64>>> = Arc::default();
    let (seen, clock) = (tries.clone(), w.rig.clock.clone());
    w.calls.on_call(
        "apply_candidate",
        Box::new(move || seen.lock().unwrap().push(clock.now_unix_ms())),
    );
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until(&mut h, |_| {
        !w.rig.consults().is_empty() && tries.lock().unwrap().len() >= 6
    })
    .await;
    assert_eq!(lkg(&w.hwd, C2).await, -10);
    assert!(!w.hwd.hwd.lock().await.status().candidate_active);
    // Not left on the hardware until the next look of the hour.
    let gap = {
        let tries = tries.lock().unwrap();
        tries[tries.len() - 1] - tries[tries.len() - 2]
    };
    assert!(gap < 10 * 60_000, "{gap}");

    w.calls.set_failing("apply_candidate", false);
    until(&mut h, |_| records(&w.rig).len() == 2).await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(records(&w.rig), stepped_back_once());
}

#[tokio::test]
async fn a_step_back_is_tried_again_after_the_daemon_could_not_be_asked() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    // The daemon stops answering for its status once the step back began.
    let calls = Arc::downgrade(&w.calls);
    let once = AtomicBool::new(false);
    w.calls.on_call(
        "knobs",
        Box::new(move || {
            if !once.swap(true, Ordering::SeqCst) {
                calls.upgrade().unwrap().set_failing("status", true);
            }
        }),
    );
    let mut h = w.spawn(finding(vec![vec![mce(10)]]));
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    assert_eq!(lkg(&w.hwd, C2).await, -10);
    assert_eq!(records(&w.rig), [(C2.to_string(), -10, TrialOutcome::Mce)]);

    w.calls.set_failing("status", false);
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(records(&w.rig), stepped_back_once());
}

/// The mark that an error was seen must not be stored while the daemon cannot
/// say what is kept: the next look finds the error again.
#[tokio::test]
async fn an_error_is_not_marked_seen_before_the_kept_value_is_read() {
    let w = Watched::new(consulting(Vec::new()), &[C2], &[C2]).await;
    w.calls.set_failing("knobs", true);
    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(mce(10));
    let mut h = w.spawn(bench);
    until(&mut h, |_| {
        w.rig.clock.now_unix_ms() > START_MS + 3 * 3_600_000
    })
    .await;
    assert_eq!(w.rig.session().last_check_ms, START_MS);
    h.close().await;

    w.calls.set_failing("knobs", false);
    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(mce(10));
    let mut h = w.rig.spawn(w.parts(bench));
    until(&mut h, |_| records(&w.rig).len() == 2).await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(records(&w.rig), stepped_back_once());
}

/// The look before an apply owes the step back in the same way.
#[tokio::test]
async fn a_step_back_found_before_an_apply_is_tried_again() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0, C1], &[C1]).await;
    waiting_for_idle(&mut w.session);
    w.calls.set_failing("apply_candidate", true);
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    let mut h = w.spawn_parts(gated(&w, finding(vec![vec![mce(1)]]), &user));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;
    assert_eq!(lkg(&w.hwd, C1).await, -10);

    w.calls.set_failing("apply_candidate", false);
    until(&mut h, |_| outcomes(&w.rig).len() == 2).await;

    assert_eq!(lkg(&w.hwd, C1).await, -9);
    assert_eq!(
        outcomes(&w.rig),
        [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)]
    );
}

/// `session` of a user who is only tested on while away, with -5 on `core0`
/// waiting.
fn waiting_for_idle(session: &mut Session) {
    session.test_mode = TestMode::IdleOnly;
    session.plan.as_mut().unwrap().phases[0].test.mode = TestMode::IdleOnly;
    session.trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id(C0),
            value: -5,
        }],
        done_after: Vec::new(),
        base: [(id(C0), 0)].into(),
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
        daemon_deaths: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
}

fn gated(w: &Watched, bench: ScriptedBench, user: &Arc<FakeActivity>) -> Parts {
    Parts {
        gate: Some(IdleGate::new(user.clone(), Arc::new(FakeAwake::default()))),
        ..w.parts(bench)
    }
}

#[tokio::test]
async fn a_long_wait_for_idle_does_not_stop_monitoring() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0, C1], &[C1]).await;
    waiting_for_idle(&mut w.session);
    let user = Arc::new(FakeActivity::new(Activity::Active));
    let bench = ScriptedBench::new(Vec::new());
    let log = bench.log();
    let mut h = w.spawn_parts(gated(&w, bench, &user));
    until_waiting(&mut h, WaitReason::NotIdle).await;
    until(&mut h, |_| {
        w.rig.clock.now_unix_ms() > START_MS + 3 * 3_600_000
    })
    .await;
    // Nothing was found, so the trial is still waiting.
    assert!(w.rig.session().trial.is_some());
    assert_eq!(w.calls.count("apply_candidate"), 0);

    log.lock()
        .unwrap()
        .push(mce_at(1, w.rig.clock.now_unix_ms() + 1));
    until(&mut h, |_| outcomes(&w.rig).len() == 2).await;
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    // Only the step back: what waited is not applied over an error unasked.
    assert_eq!(w.calls.count("apply_candidate"), 1);
    assert_eq!(lkg(&w.hwd, C1).await, -9);
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::Monitoring]);
    assert_eq!(w.rig.session().trial, None);
}

#[tokio::test]
async fn an_error_before_the_apply_steps_back_while_monitoring() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0, C1], &[C1]).await;
    waiting_for_idle(&mut w.session);
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    let mut h = w.spawn_parts(gated(&w, finding(vec![vec![mce(1)]]), &user));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(w.calls.count("apply_candidate"), 1);
    assert_eq!(lkg(&w.hwd, C1).await, -9);
    assert_eq!(
        outcomes(&w.rig),
        [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)]
    );
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
}

#[tokio::test]
async fn an_error_blamed_on_a_candidate_is_not_blamed_on_what_is_kept() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0], &[C0]).await;
    w.session.trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id(C0),
            value: -15,
        }],
        done_after: Vec::new(),
        base: [(id(C0), -10)].into(),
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
        daemon_deaths: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    let mut bench = ScriptedBench::new(Vec::new());
    let (log, clock) = (bench.log(), w.rig.clock.clone());
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            log.lock().unwrap().push(mce_at(0, clock.now_unix_ms()));
        }
    }));
    let mut h = w.spawn(bench);
    until(&mut h, |_| {
        w.rig.clock.now_unix_ms() > START_MS + 5 * 3_600_000
    })
    .await;

    assert_eq!(outcomes(&w.rig), [(-15, TrialOutcome::Mce)]);
    assert_eq!(lkg(&w.hwd, C0).await, -10);
}

#[tokio::test]
async fn resume_continues_phase_and_pending_reasons() {
    let down = Arc::new(AtomicBool::new(true));
    let model = unreachable_while(
        down.clone(),
        AiError::Unreachable("down".into()),
        Arc::default(),
        Arc::default(),
    );
    let (rig, hwd) = Rig::new(model).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::NoConnection).await;
    h.close().await;
    assert_eq!(rig.session().pending_reasons, [ConsultReason::PhaseStart]);
    let asked = rig.consults().len();
    down.store(false, Ordering::SeqCst);

    let mut h = rig.spawn(rig.parts(&hwd));
    until_planned(&mut h).await;

    assert_eq!(rig.plans(), 1);
    let consult = &rig.consults()[asked];
    assert_eq!(consult.reasons, [ConsultReason::PhaseStart]);
    assert_eq!(consult.phase.as_ref().unwrap().id, "co");
}

#[tokio::test]
async fn pending_events_keep_the_newest() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0], &[]).await;
    let old = aituner_ai::EventBrief::from(&aituner_schema::EventKind::FactoryReset);
    w.session.pending_events = vec![old.clone(); 60];
    w.session.pending_reasons = vec![ConsultReason::Scheduled];
    // Something new for the daemon's log.
    {
        let mut core = w.hwd.hwd.lock().await;
        let change = KnobChange {
            knob: id(C0),
            value: -5,
        };
        core.apply_candidate(&[change], Instant::now()).unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    let mut h = w.spawn(ScriptedBench::new(Vec::new()));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    let events = &w.rig.consults()[0].events;
    assert_eq!(events.len(), 50);
    assert_ne!(events.last(), Some(&old));
}

/// Monitoring with -15 on `core0` left unjudged by a brain that ran in the
/// boot `a`, and a machine check on that core logged since. The computer is
/// in the boot `now`.
async fn unjudged_from_boot_a(now: &str) -> (Watched, ExecHarness) {
    let mut w = Watched::new(consulting(Vec::new()), &[C0], &[C0]).await;
    w.session.trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id(C0),
            value: -15,
        }],
        done_after: Vec::new(),
        base: [(id(C0), -10)].into(),
        interruptions: 0,
        applied_ms: Some(START_MS),
        applied_boot: Some("a".into()),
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
        daemon_deaths: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    w.rig.clock.advance(Duration::from_secs(60));
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot(now);
    bench.log().lock().unwrap().push(mce_at(0, START_MS + 1));
    let mut h = w.spawn(bench);
    until(&mut h, |_| !w.rig.consults().is_empty()).await;
    (w, h)
}

#[tokio::test]
async fn errors_of_another_boot_are_not_blamed_on_the_candidate() {
    let (w, _h) = unjudged_from_boot_a("b").await;

    // They were raised by what is kept, and monitoring still sees them.
    assert_eq!(
        outcomes(&w.rig),
        [
            (-15, TrialOutcome::Interrupted),
            (-10, TrialOutcome::Mce),
            (-9, TrialOutcome::SteppedBack),
        ]
    );
    assert_eq!(w.calls.count("mark_failed"), 0);
    assert_eq!(w.rig.session().trial, None);
}

#[tokio::test]
async fn errors_of_the_same_boot_are_blamed_on_the_candidate() {
    let (w, _h) = unjudged_from_boot_a("a").await;

    assert_eq!(outcomes(&w.rig), [(-15, TrialOutcome::Mce)]);
    assert_eq!(lkg(&w.hwd, C0).await, -10);
}

#[tokio::test]
async fn the_boot_is_saved_with_the_apply_time() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0], &[]).await;
    w.session.trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id(C0),
            value: -5,
        }],
        done_after: Vec::new(),
        base: [(id(C0), 0)].into(),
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
        daemon_deaths: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    let saved = saved_at(&w, "apply_candidate");
    let mut bench = ScriptedBench::new(Vec::new());
    bench.set_boot("a");
    let mut h = w.spawn(bench);
    until(&mut h, |_| outcomes(&w.rig).len() == 1).await;

    let trial = saved.lock().unwrap().clone().unwrap().trial.unwrap();
    assert_eq!(trial.applied_boot.as_deref(), Some("a"));
    assert!(trial.applied_ms.is_some());
}

/// The session as stored when `method` of the daemon is first called.
fn saved_at(w: &Watched, method: &'static str) -> Arc<Mutex<Option<Session>>> {
    let saved: Arc<Mutex<Option<Session>>> = Arc::default();
    let (slot, db) = (saved.clone(), w.rig.db());
    w.calls.on_call(
        method,
        Box::new(move || {
            let store = HistoryStore::open(&db).unwrap();
            let session = store.load_session().unwrap();
            let mut slot = slot.lock().unwrap();
            if slot.is_none() {
                *slot = session;
            }
        }),
    );
    saved
}

/// A brain that ends in the middle of a step back must not take it again.
#[tokio::test]
async fn the_look_is_saved_before_the_step_back() {
    for before_apply in [false, true] {
        let mut w = Watched::new(consulting(Vec::new()), &[C0, C1], &[C1]).await;
        let mut parts_user = None;
        if before_apply {
            waiting_for_idle(&mut w.session);
            parts_user = Some(Arc::new(FakeActivity::new(Activity::Idle {
                since_unix_ms: 1,
            })));
        }
        let saved = saved_at(&w, "apply_candidate");
        let bench = finding(vec![vec![mce(1)]]);
        let mut h = match &parts_user {
            Some(user) => w.spawn_parts(gated(&w, bench, user)),
            None => w.spawn(bench),
        };
        until(&mut h, |_| outcomes(&w.rig).len() == 2).await;

        let saved = saved.lock().unwrap().clone().unwrap();
        assert!(saved.last_check_ms > START_MS, "{before_apply}");
        assert_eq!(saved.trial, None, "{before_apply}");
        let reason = if before_apply {
            ConsultReason::ErrorEvent
        } else {
            ConsultReason::Monitoring
        };
        assert_eq!(saved.pending_reasons, [reason], "{before_apply}");
    }
}

/// An error logged while the log is being read is left for the next look,
/// whether the read was before an apply or at the end of an attempt.
#[tokio::test]
async fn an_error_logged_during_a_read_is_not_skipped() {
    for before_apply in [true, false] {
        let mut w = Watched::new(consulting(Vec::new()), &[C0, C1], &[C0, C1]).await;
        w.session.trial = Some(PendingTrial {
            changes: vec![KnobChange {
                knob: id(C0),
                value: -15,
            }],
            done_after: Vec::new(),
            base: [(id(C0), -10)].into(),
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
            daemon_deaths: 0,
            not_run: Default::default(),
            progress: Default::default(),
            returns: Default::default(),
            attempt: None,
        });
        let mut bench = ScriptedBench::new(Vec::new());
        let (log, clock) = (bench.log(), w.rig.clock.clone());
        if before_apply {
            log.lock().unwrap().push(mce(0));
        } else {
            let (log, clock) = (log.clone(), clock.clone());
            let once = AtomicBool::new(false);
            bench.on_run(Box::new(move |_| {
                if !once.swap(true, Ordering::SeqCst) {
                    log.lock().unwrap().push(mce_at(0, clock.now_unix_ms()));
                }
            }));
        }
        let once = AtomicBool::new(false);
        bench.on_look(Box::new(move |found| {
            if !found.is_empty() && !once.swap(true, Ordering::SeqCst) {
                log.lock().unwrap().push(mce_at(1, clock.now_unix_ms() + 1));
                clock.advance(Duration::from_secs(10));
            }
        }));
        let mut h = w.spawn(bench);
        until(&mut h, |_| {
            w.rig.clock.now_unix_ms() > START_MS + 5 * 3_600_000
        })
        .await;

        assert_eq!(lkg(&w.hwd, C1).await, -9, "before apply: {before_apply}");
    }
}

/// `w` with the phase of its plan still open, as in a session that has not
/// gone through every phase yet.
fn in_open_phase(w: &mut Watched, mode: TestMode) {
    w.session.phase_index = 0;
    w.session.stage = Stage::Testing;
    w.session.test_mode = mode;
    w.session.plan.as_mut().unwrap().phases[0].test.mode = mode;
}

/// A kept value that raises a machine check while a phase is open is
/// recorded and stepped back, as it is while monitoring.
#[tokio::test]
async fn an_error_found_in_an_open_phase_owes_the_kept_value_a_step_back() {
    for mode in [TestMode::IdleOnly, TestMode::NormalUse] {
        let mut w = Watched::new(consulting(Vec::new()), &[C0, C2], &[C2]).await;
        in_open_phase(&mut w, mode);
        let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
        // The look at the end of the wait finds the error of core 2.
        let mut h = w.spawn_parts(gated(&w, finding(vec![vec![mce(10)]]), &user));
        until(&mut h, |_| !w.rig.consults().is_empty()).await;

        assert_eq!(lkg(&w.hwd, C2).await, -9, "{mode:?}");
        assert_eq!(records(&w.rig), stepped_back_once(), "{mode:?}");
        assert!(
            w.rig.consults()[0]
                .reasons
                .contains(&ConsultReason::ErrorEvent),
            "{mode:?}: {:?}",
            w.rig.consults()[0].reasons
        );
    }
}

/// The look before an apply, with a phase open, owes the step back too.
#[tokio::test]
async fn an_error_before_an_apply_in_an_open_phase_owes_the_kept_value_a_step_back() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0, C1], &[C1]).await;
    in_open_phase(&mut w, TestMode::IdleOnly);
    waiting_for_idle(&mut w.session);
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    let mut h = w.spawn_parts(gated(&w, finding(vec![vec![mce(1)]]), &user));
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(lkg(&w.hwd, C1).await, -9);
    assert_eq!(
        outcomes(&w.rig),
        [(-10, TrialOutcome::Mce), (-9, TrialOutcome::SteppedBack)]
    );
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
}

/// With a phase open, an error is not marked as seen before the kept value
/// is read, and no consultation is made about it until it is taken up.
#[tokio::test]
async fn an_error_in_an_open_phase_is_not_marked_seen_before_the_kept_value_is_read() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0, C2], &[C2]).await;
    in_open_phase(&mut w, TestMode::NormalUse);
    w.calls.set_failing("knobs", true);
    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(mce(10));
    let mut h = w.spawn(bench);
    until(&mut h, |_| {
        w.rig.clock.now_unix_ms() > START_MS + 3 * 3_600_000
    })
    .await;
    assert_eq!(w.rig.session().last_check_ms, START_MS);
    assert!(w.rig.consults().is_empty());
    assert!(
        !w.rig
            .session()
            .pending_reasons
            .contains(&ConsultReason::ErrorEvent)
    );
    h.close().await;

    w.calls.set_failing("knobs", false);
    let bench = ScriptedBench::new(Vec::new());
    bench.log().lock().unwrap().push(mce(10));
    let mut h = w.rig.spawn(w.parts(bench));
    until(&mut h, |_| records(&w.rig).len() == 2).await;

    assert_eq!(lkg(&w.hwd, C2).await, -9);
    assert_eq!(records(&w.rig), stepped_back_once());
}

/// A machine check of a kept core that is not under test is not blamed on the
/// trial of another core; the trial's own value is blamed as before, and the
/// kept value of the other core is recorded and stepped back.
#[tokio::test]
async fn an_error_naming_a_kept_core_outside_the_trial_owes_that_core_a_step_back() {
    let mut w = Watched::new(consulting(Vec::new()), &[C0, C3], &[C3]).await;
    w.session.trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id(C0),
            value: -5,
        }],
        done_after: Vec::new(),
        base: [(id(C0), 0)].into(),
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
        daemon_deaths: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    let mut bench = ScriptedBench::new(Vec::new());
    let (log, clock) = (bench.log(), w.rig.clock.clone());
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            log.lock().unwrap().push(mce_at(3, clock.now_unix_ms()));
        }
    }));
    let mut h = w.spawn(bench);
    until(&mut h, |_| records(&w.rig).len() >= 3).await;
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    let records = records(&w.rig);
    // The trial's own value stays blamed.
    assert!(
        records.contains(&(C0.to_string(), -5, TrialOutcome::Mce)),
        "{records:?}"
    );
    // The kept value of the core the error names is recorded and stepped back.
    assert!(
        records.contains(&(C3.to_string(), -10, TrialOutcome::Mce)),
        "{records:?}"
    );
    assert!(
        records.contains(&(C3.to_string(), -9, TrialOutcome::SteppedBack)),
        "{records:?}"
    );
    assert_eq!(lkg(&w.hwd, C3).await, -9);
    assert_eq!(lkg(&w.hwd, C0).await, 0);
}

/// An error that names the core under test only blames the trial.
#[tokio::test]
async fn an_error_naming_the_core_under_test_owes_no_step_back_to_its_kept_value() {
    let mut w = Watched::new(consulting(Vec::new()), &[C3], &[C3]).await;
    w.session.trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id(C3),
            value: -15,
        }],
        done_after: Vec::new(),
        base: [(id(C3), -10)].into(),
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
        daemon_deaths: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    let mut bench = ScriptedBench::new(Vec::new());
    let (log, clock) = (bench.log(), w.rig.clock.clone());
    let once = AtomicBool::new(false);
    bench.on_run(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            log.lock().unwrap().push(mce_at(3, clock.now_unix_ms()));
        }
    }));
    let mut h = w.spawn(bench);
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(outcomes(&w.rig), [(-15, TrialOutcome::Mce)]);
    assert_eq!(lkg(&w.hwd, C3).await, -10);
}

/// What stops the model from being asked while the brain keeps watching.
#[derive(Debug, Clone, Copy)]
enum Blocker {
    /// The provider refuses the key at the first question.
    RefusedKey,
    /// The model failed its exam.
    FailedExam,
}

/// A model that refuses every decision with a payment error.
fn refusing_model() -> FakeProvider {
    FakeProvider::responder(|request: &CompletionRequest| {
        if request.purpose == Purpose::Decision {
            return Err(AiError::Http {
                status: 402,
                body: "pay".into(),
            });
        }
        good_model(request)
    })
}

/// `w` with a phase open, a consultation waiting to be made and a model that
/// cannot be asked until the user starts again.
fn blocked_in_open_phase(w: &mut Watched, mode: TestMode, blocker: Blocker) {
    in_open_phase(w, mode);
    w.session.pending_reasons = vec![ConsultReason::Scheduled];
    w.session.next_consult_minutes = Some(30);
    if let Blocker::FailedExam = blocker {
        let cfg = crate::executor::config();
        w.rig
            .store()
            .record_qualification(&cfg.provider, &cfg.model, false, "failed", START_MS + 1)
            .unwrap();
    }
}

/// Notes the simulated time of every call to `method` of the daemon.
fn times_of(w: &Watched, method: &'static str) -> Arc<Mutex<Vec<u64>>> {
    let times: Arc<Mutex<Vec<u64>>> = Arc::default();
    let (seen, clock) = (times.clone(), w.rig.clock.clone());
    w.calls.on_call(
        method,
        Box::new(move || seen.lock().unwrap().push(clock.now_unix_ms())),
    );
    times
}

/// With a phase open and the model unable to be asked, a kept value that
/// raised a machine check is stepped back within the asked interval, and no
/// question is paid for meanwhile.
#[tokio::test]
async fn a_blocked_model_in_an_open_phase_still_steps_back_a_kept_value_that_raised_an_error() {
    for blocker in [Blocker::RefusedKey, Blocker::FailedExam] {
        for mode in [TestMode::NormalUse, TestMode::IdleOnly] {
            let mut w = Watched::new(refusing_model(), &[C0, C2], &[C2]).await;
            blocked_in_open_phase(&mut w, mode, blocker);
            let written = times_of(&w, "apply_candidate");
            let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
            let bench = ScriptedBench::new(Vec::new());
            bench.log().lock().unwrap().push(mce(10));
            let mut h = w.spawn_parts(gated(&w, bench, &user));
            until(&mut h, |_| records(&w.rig).len() == 2).await;

            let label = format!("{blocker:?}, {mode:?}");
            assert_eq!(lkg(&w.hwd, C2).await, -9, "{label}");
            assert_eq!(records(&w.rig), stepped_back_once(), "{label}");
            let late = written.lock().unwrap()[0] - START_MS;
            assert!(late <= 30 * 60_000, "{label}: {late} ms after the start");
            // Nothing was paid for beyond the one question that was refused.
            let asked = match blocker {
                Blocker::RefusedKey => 1,
                Blocker::FailedExam => 0,
            };
            assert_eq!(
                w.rig.model.requests().len() - w.rig.plans(),
                asked,
                "{label}"
            );
            h.close().await;
        }
    }
}

/// What the daemon logs while the model cannot be asked is taken up at the
/// asked interval in an open phase too.
#[tokio::test]
async fn a_blocked_model_in_an_open_phase_still_takes_up_what_the_daemon_logs() {
    for blocker in [Blocker::RefusedKey, Blocker::FailedExam] {
        let mut w = Watched::new(refusing_model(), &[C0], &[]).await;
        blocked_in_open_phase(&mut w, TestMode::NormalUse, blocker);
        let mut h = w.spawn(ScriptedBench::new(Vec::new()));
        until_waiting_any(&mut h).await;
        w.calls
            .inject_event(aituner_schema::EventKind::HeartbeatLost);
        until(&mut h, |_| !w.rig.session().pending_events.is_empty()).await;
        h.close().await;
    }
}

/// The wait a failed call asked for is not made longer by the looks at the
/// log: a retry that is due comes on time.
#[tokio::test]
async fn a_blocked_model_in_an_open_phase_is_retried_when_the_retry_is_due() {
    let clock = Arc::new(Mutex::new(None));
    let asked: Arc<Mutex<Vec<u64>>> = Arc::default();
    let model = unreachable_while(
        Arc::new(AtomicBool::new(true)),
        AiError::Unreachable("down".into()),
        clock.clone(),
        asked.clone(),
    );
    let mut w = Watched::new(model, &[C0], &[]).await;
    blocked_in_open_phase(&mut w, TestMode::NormalUse, Blocker::RefusedKey);
    *clock.lock().unwrap() = Some(w.rig.clock.clone());
    let mut parts = w.parts(ScriptedBench::new(Vec::new()));
    parts.cfg.no_connection_retry = Duration::from_secs(7 * 60);
    let mut h = w.spawn_parts(parts);
    until(&mut h, |_| asked.lock().unwrap().len() >= 6).await;
    h.close().await;

    let asked = asked.lock().unwrap().clone();
    for pair in asked.windows(2) {
        assert_eq!(pair[1] - pair[0], 7 * 60_000, "{asked:?}");
    }
}

/// Waits until the executor waits for whatever reason.
async fn until_waiting_any(h: &mut ExecHarness) {
    until(h, |s| s.stage == Stage::Waiting).await;
}
