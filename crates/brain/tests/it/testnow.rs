//! "Test now": a trial that waits for use is tested at once with the verified
//! loads, on the user's say, with the simulated clock.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aituner_ai::{ConsultReason, RejectReason, Rejected, TrialOutcome};
use aituner_brain::{Clock, Command, IdleGate, Session};
use aituner_platform::Activity;
use aituner_schema::{CoreSelector, PatternKind, PlannedPattern, Stage, WaitReason};

use crate::executor::{C0, Key, START_MS, decision, until};
use crate::support::{CountingHwd, FakeActivity, FakeAwake};
use crate::trial::{consulting, planned};
use crate::untested::{World, idle, trial_of_minus_five};
use crate::usage::MINUTE;

/// Waits (in real time) until `condition` holds.
async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let wait = async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .unwrap_or_else(|_| panic!("not reached: {what}"));
}

fn minutes_now(w: &World) -> u64 {
    (w.rig.clock.now_unix_ms() - START_MS) / MINUTE
}

/// The session of a trial of `-5` that was put off.
pub(crate) fn deferred_of_minus_five(seq: u64) -> Session {
    let mut session = trial_of_minus_five(seq);
    session.deferred_trial = session.trial.take();
    session
}

#[tokio::test]
async fn test_now_cuts_the_wait_of_an_extended_trial_short_and_judges_it_on_the_loads() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let parts = w.parts(Some(idle()));
    // The trial's minutes and one slice of the wait go by; the next slice lasts
    // until something cuts it.
    *w.bench.hold_watching_after.lock().unwrap() = Some(2);
    let mut h = w.rig.spawn(parts);
    let bench = w.bench.clone();
    wait_until("the second slice of the wait", || {
        bench.runs(false).len() >= 3
    })
    .await;
    assert!(h.status.borrow().trial_waits);
    assert!(bench.runs(true).is_empty());
    let sent = minutes_now(&w);

    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    // The trial was kept on what the loads showed, at once.
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    assert_eq!(w.hardware(C0).await, (-5, false));
    let loads = bench.runs(true);
    assert_eq!(loads.len(), 1, "{loads:?}");
    assert_eq!(loads[0].duration, Duration::from_secs(60));
    let taken = minutes_now(&w) - sent;
    assert!(taken <= 3, "{taken} minutes");
    // The window of the load is the window of a load: no busy time is told.
    let windows = w.rig.store().windows_since(0, 1000).unwrap();
    let loaded: Vec<_> = windows.iter().filter(|window| window.load).collect();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].busy_minutes, None);
    assert!(!h.status.borrow().trial_waits);
    h.close().await;
}

#[tokio::test]
async fn test_now_applies_a_deferred_trial_first_and_judges_it_on_the_loads() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    assert!(w.bench.runs(true).is_empty());
    // Whatever the model could be asked, the flag says a trial waits.
    wait_until("the status of a deferred trial", || {
        h.status.borrow().trial_waits
    })
    .await;

    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Passed)]
    );
    // Nobody was asked about it before the trial's end.
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    assert_eq!(w.hardware(C0).await, (-5, false));
    assert_eq!(w.bench.runs(true).len(), 1);
    assert!(w.rig.session().deferred_trial.is_none());
    h.close().await;
}

#[tokio::test]
async fn test_now_with_nothing_waiting_does_nothing() {
    let mut w = World::new(consulting(Vec::new()), |seq| planned(seq, &[C0])).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| s.waiting == Some(WaitReason::NotEnoughUse)).await;
    assert!(!h.status.borrow().trial_waits);

    h.send(Command::TestNow).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(w.bench.runs(true).is_empty());
    assert!(w.outcomes().is_empty());
    assert!(w.rig.consults().is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    // And it goes on as it did.
    assert!(!h.status.borrow().trial_waits);
    h.close().await;
}

#[tokio::test]
async fn test_now_cannot_apply_a_value_that_normal_use_forbids_on_real_hardware() {
    // A trial of `-5` is a step away from stability. On real hardware that
    // needs loads that only `idle_only` mode runs, so test now, which only
    // brings the loads, may not try it either.
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let counting = Arc::new(CountingHwd::new(parts.hwd.clone()));
    counting.pretend_real_hardware();
    parts.hwd = counting.clone();
    let mut h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;

    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(counting.count("reserve_candidate"), 0);
    assert_eq!(counting.count("apply_candidate"), 0);
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    let told = &w.rig.consults()[0];
    assert_eq!(told.reasons, [ConsultReason::Rejected]);
    assert!(
        told.rejections.iter().any(|r| matches!(
            r,
            Rejected::Action {
                reason: RejectReason::CoNeedsTestLoad,
                ..
            }
        )),
        "{:?}",
        told.rejections
    );
    assert!(w.outcomes().is_empty());
    h.close().await;
}

#[tokio::test]
async fn a_stop_during_a_test_now_run_ends_it_and_takes_the_candidate_back() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    w.bench.hold_loads.store(true, Ordering::SeqCst);

    h.send(Command::TestNow).await;
    let bench = w.bench.clone();
    wait_until("the load run", || bench.runs(true).len() == 1).await;
    // The candidate is on the hardware for it.
    assert!(w.hardware(C0).await.1);
    let before = minutes_now(&w);
    h.send(Command::Stop).await;
    until(&mut h, |s| s.stage == Stage::Stopped).await;
    w.until_clean(&h).await;

    assert_eq!(w.hardware(C0).await, (0, false));
    let session = w.rig.session();
    assert!(session.user_stopped);
    assert!(session.trial.is_none() && session.deferred_trial.is_none());
    // The run was cut, not waited out.
    assert!(minutes_now(&w) - before <= 1);
    // Nothing was decided about the values by it.
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    h.close().await;
}

#[tokio::test]
async fn test_now_runs_with_the_user_at_the_computer_and_keeps_it_awake() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    // The user is there all the time, which idle-only mode would wait for.
    let awake = Arc::new(FakeAwake::default());
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, awake.clone()));
    let mut h = w.rig.spawn(parts);
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    assert_eq!(awake.taken(), 0);

    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.bench.runs(true).len(), 1);
    assert_eq!(w.outcomes().last().unwrap().1, TrialOutcome::Passed);
    // Kept awake for the loads, and let go of after them.
    assert!(awake.taken() >= 1);
    assert_eq!(awake.held(), 0);
    h.close().await;
}

#[tokio::test]
async fn what_the_model_is_to_be_told_comes_before_the_test() {
    // An error is waiting to be told, and the user asks to test at once: the
    // model is asked first, and the trial that was put off is still there.
    let model = consulting(vec![Ok(decision("[]", ""))]);
    let mut w = World::new(model, |seq| Session {
        pending_reasons: vec![ConsultReason::ErrorEvent],
        ..deferred_of_minus_five(seq)
    })
    .await;
    let mut h = w.spawn(Some(idle()));
    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 2).await;

    let consults = w.rig.consults();
    assert_eq!(consults[0].reasons, [ConsultReason::ErrorEvent]);
    assert_eq!(consults[0].deferred_trial.len(), 1);
    assert_eq!(consults[1].reasons, [ConsultReason::TrialPassed]);
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.bench.runs(true).len(), 1);
    h.close().await;
}

#[tokio::test]
async fn test_now_does_not_wait_for_a_model_that_cannot_be_asked() {
    let mut w = World::new(consulting(Vec::new()), |seq| Session {
        pending_reasons: vec![ConsultReason::ErrorEvent],
        ..deferred_of_minus_five(seq)
    })
    .await;
    w.rig.set_key(Key::Missing);
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| s.waiting == Some(WaitReason::NoApiKey)).await;
    assert!(h.status.borrow().trial_waits);

    h.send(Command::TestNow).await;
    wait_until("the trial passed", || {
        w.outcomes()
            .iter()
            .any(|(_, outcome)| *outcome == TrialOutcome::Passed)
    })
    .await;

    assert_eq!(w.bench.runs(true).len(), 1);
    assert!(w.rig.consults().is_empty());
    h.close().await;
}

#[tokio::test]
async fn test_now_waits_out_the_sleep_of_the_computer_and_then_runs_the_loads() {
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let counting = Arc::new(CountingHwd::new(parts.hwd.clone()));
    // The daemon refuses to put anything on while the computer sleeps.
    counting.set_refusing("apply_candidate", aituner_schema::ApiError::Sleeping);
    parts.hwd = counting.clone();
    let mut h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;

    h.send(Command::TestNow).await;
    let tries = counting.clone();
    wait_until("the apply was tried", || {
        tries.count("apply_candidate") >= 2
    })
    .await;
    // Nothing was run, nothing was decided, and the request is still there.
    assert!(w.bench.runs(true).is_empty());
    assert!(w.outcomes().is_empty());
    assert!(w.rig.session().trial.is_some());

    // Awake again: the loads run.
    counting.set_refusing_none("apply_candidate");
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.bench.runs(true).len(), 1);
    h.close().await;
}

/// Every load the bench ran, as `(kind, cpu, seconds)`.
fn loads_of(w: &World) -> Vec<(PatternKind, Option<u32>, u64)> {
    w.bench
        .runs(true)
        .iter()
        .map(|run| (run.kind, run.cpu, run.duration.as_secs()))
        .collect()
}

#[tokio::test]
async fn test_now_runs_real_work_even_where_the_phase_only_idles() {
    // The pattern of the phase does no work. A load that does none shows
    // nothing, so the trial is tested with the heaviest one for its minutes.
    let only_idle = |seq| {
        let mut session = deferred_of_minus_five(seq);
        session.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::Idle,
            core: CoreSelector::All,
            minutes: 1,
            period_ms: None,
        }];
        session
    };
    let mut w = World::new(consulting(Vec::new()), only_idle).await;
    let mut h = w.spawn(Some(idle()));
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(loads_of(&w), [(PatternKind::CpuAllCoreHeavy, None, 60)]);
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    h.close().await;
}

#[tokio::test]
async fn test_now_leaves_out_the_idle_patterns_of_a_phase_that_also_works() {
    let session = |seq| {
        let mut session = deferred_of_minus_five(seq);
        let test = &mut session.plan.as_mut().unwrap().phases[0].test;
        test.patterns = vec![
            PlannedPattern {
                kind: PatternKind::Idle,
                core: CoreSelector::All,
                minutes: 1,
                period_ms: None,
            },
            PlannedPattern {
                kind: PatternKind::CpuSingleCoreLight,
                core: CoreSelector::One(0),
                minutes: 2,
                period_ms: None,
            },
        ];
        session
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let mut h = w.spawn(Some(idle()));
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(
        loads_of(&w),
        [(PatternKind::CpuSingleCoreLight, Some(0), 120)]
    );
    assert_eq!(w.outcomes().last().unwrap().1, TrialOutcome::Passed);
    h.close().await;
}

/// An awake lock that takes a while to be given, until the test lets it.
#[derive(Default)]
struct SlowAwake {
    taken: std::sync::atomic::AtomicUsize,
    held: Arc<std::sync::atomic::AtomicUsize>,
    given: std::sync::atomic::AtomicBool,
}

struct Guard(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl aituner_brain::AwakeLock for SlowAwake {
    fn acquire<'a>(
        &'a self,
        _why: &'a str,
    ) -> aituner_ai::BoxFuture<'a, Result<Box<dyn Send>, aituner_platform::PlatformError>> {
        Box::pin(async move {
            self.taken.fetch_add(1, Ordering::SeqCst);
            while !self.given.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            self.held.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Guard(self.held.clone())) as Box<dyn Send>)
        })
    }
}

#[tokio::test]
async fn the_awake_lock_for_test_now_is_taken_even_if_another_request_comes_meanwhile() {
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let awake = Arc::new(SlowAwake::default());
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, awake.clone()));
    // The loads are held, so that the lock can be looked at while they run.
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;

    h.send(Command::TestNow).await;
    wait_until("the lock is asked for", || {
        awake.taken.load(Ordering::SeqCst) >= 1
    })
    .await;
    // Another request while the lock is being given.
    h.send(Command::TestNow).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    awake.given.store(true, Ordering::SeqCst);
    let bench = w.bench.clone();
    wait_until("the load run", || bench.runs(true).len() == 1).await;

    assert_eq!(awake.held.load(Ordering::SeqCst), 1);
    h.close().await;
}

#[tokio::test]
async fn a_stop_takes_the_candidate_back_even_while_the_awake_lock_does_not_answer() {
    // An extended trial, a lock that never answers, test-now, then stop: the
    // candidate is off within a second.
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let awake = Arc::new(SlowAwake::default());
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, awake.clone()));
    *w.bench.hold_watching_after.lock().unwrap() = Some(2);
    let mut h = w.rig.spawn(parts);
    let bench = w.bench.clone();
    wait_until("the second round of the wait", || {
        bench.runs(false).len() >= 3
    })
    .await;
    h.send(Command::TestNow).await;
    wait_until("the lock is asked for", || {
        awake.taken.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert!(w.hardware(C0).await.1);

    h.send(Command::Stop).await;
    let off = async {
        until(&mut h, |s| s.stage == Stage::Stopped).await;
        w.until_clean(&h).await;
    };
    tokio::time::timeout(Duration::from_secs(1), off)
        .await
        .expect("the candidate is taken back within a second");
    assert_eq!(w.hardware(C0).await, (0, false));
    assert!(w.bench.runs(true).is_empty());
    h.close().await;
}

#[tokio::test]
async fn a_closed_channel_ends_the_wait_for_the_awake_lock_too() {
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let awake = Arc::new(SlowAwake::default());
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, awake.clone()));
    let h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    wait_until("the lock is asked for", || {
        awake.taken.load(Ordering::SeqCst) >= 1
    })
    .await;
    // The brain is shut down.
    let ended = tokio::time::timeout(Duration::from_secs(1), h.close()).await;
    assert!(ended.is_ok(), "the executor ends within a second");
    assert!(w.bench.runs(true).is_empty());
}

#[tokio::test]
async fn a_lock_that_never_answers_is_given_up_and_the_loads_run_without_it() {
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let awake = Arc::new(SlowAwake::default());
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, awake.clone()));
    let mut h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    // As when there is no idle gate: tested, without the lock.
    assert_eq!(w.bench.runs(true).len(), 1);
    assert_eq!(w.outcomes().last().unwrap().1, TrialOutcome::Passed);
    assert_eq!(awake.held.load(Ordering::SeqCst), 0);
    h.close().await;
}

/// A deferred trial of `-5` on core 0 whose phase only loads core 1.
fn loading_the_other_core(seq: u64) -> Session {
    let mut session = deferred_of_minus_five(seq);
    session.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
        kind: PatternKind::CpuSingleCoreLight,
        core: CoreSelector::One(1),
        minutes: 1,
        period_ms: None,
    }];
    session
}

#[tokio::test]
async fn test_now_adds_a_light_load_on_every_tuned_core_the_phase_does_not_load() {
    // P6: the phase loads core 1 only, the trial tunes core 0.
    let mut w = World::new(consulting(Vec::new()), loading_the_other_core).await;
    let mut h = w.spawn(Some(idle()));
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    let loads = loads_of(&w);
    assert!(
        loads.contains(&(PatternKind::CpuSingleCoreLight, Some(1), 60)),
        "{loads:?}"
    );
    assert!(
        loads.contains(&(PatternKind::CpuSingleCoreLight, Some(0), 60)),
        "{loads:?}"
    );
    assert_eq!(w.outcomes().last().unwrap().1, TrialOutcome::Passed);
    h.close().await;
}

#[tokio::test]
async fn a_deferred_trial_that_has_nothing_left_to_try_does_not_leave_a_stale_waiting_flag() {
    // The value was kept by other means while the trial was put off, so
    // test-now finds nothing to try. The status must say so at once: the
    // next look at the daemon, which follows, already sees no trial waiting.
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    {
        let mut core = w.hwd.hwd.lock().await;
        let change = [aituner_schema::KnobChange {
            knob: C0.parse().unwrap(),
            value: -5,
        }];
        core.apply_candidate(&change, std::time::Instant::now())
            .unwrap();
        core.promote_candidate(std::time::Instant::now()).unwrap();
    }
    let mut parts = w.parts(Some(idle()));
    let counting = Arc::new(CountingHwd::new(parts.hwd.clone()));
    parts.hwd = counting.clone();
    let h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    // What the status said at every look at the daemon after the request.
    let seen: Arc<std::sync::Mutex<Vec<bool>>> = Arc::default();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (status, record, on) = (h.status.clone(), seen.clone(), armed.clone());
    counting.on_call(
        "status",
        Box::new(move || {
            if on.load(Ordering::SeqCst) {
                record.lock().unwrap().push(status.borrow().trial_waits);
            }
        }),
    );
    armed.store(true, Ordering::SeqCst);
    h.send(Command::TestNow).await;
    let looks = seen.clone();
    wait_until("the daemon was looked at twice", || {
        looks.lock().unwrap().len() >= 2
    })
    .await;

    let seen = seen.lock().unwrap().clone();
    assert!(!seen[1], "{seen:?}");
    assert!(w.bench.runs(true).is_empty());
    assert!(w.rig.session().deferred_trial.is_none());
    h.close().await;
}

#[tokio::test]
async fn a_saved_normal_use_trial_on_a_core_the_layout_lacks_is_refused_before_the_apply() {
    // The daemon offers core 3's curve optimizer, but the brain's layout of
    // the processor has no such core: in normal use with a use source the
    // saved trial is refused before anything is applied.
    const C3: &str = "cpu.co.core3";
    let session = |seq| {
        let mut session = crate::trial::with_trial(seq, &[(C3, -5)]);
        session.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::One(0),
            minutes: 1,
            period_ms: None,
        }];
        session
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let mut parts = w.parts(Some(idle()));
    parts.cores = crate::executor::cores()[..3].to_vec();
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    parts.hwd = counting.clone();
    let h = w.rig.spawn(parts);
    // The model ends the phase in its answer to the refusal and is asked again
    // about the next one: waiting for that call shows the refusal is told once.
    // The wait relies on the fake model's default answer ending the phase.
    wait_until("the consultation after the refusal", || {
        w.rig.consults().len() >= 2
    })
    .await;
    h.close().await;

    assert_eq!(counting.count("apply_candidate"), 0);
    assert!(w.outcomes().is_empty());
    let consults = w.rig.consults();
    let refusals = consults
        .iter()
        .filter(|c| c.reasons.contains(&ConsultReason::Rejected) || !c.rejections.is_empty())
        .count();
    assert_eq!(refusals, 1, "{consults:?}");
    assert_eq!(consults[0].reasons, [ConsultReason::Rejected]);
    assert_eq!(
        consults[0].rejections,
        [aituner_ai::Rejected::Action {
            knob: C3.parse().unwrap(),
            value: -5,
            reason: aituner_ai::RejectReason::CannotLoadCore,
        }]
    );
}

#[tokio::test]
async fn the_status_says_the_computer_may_sleep_when_the_awake_lock_was_given_up() {
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let awake = Arc::new(SlowAwake::default());
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, awake.clone()));
    // The loads are held, so that the status can be read while they run.
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let mut h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    assert!(!h.status.borrow().awake_lock_missing);

    h.send(Command::TestNow).await;
    let bench = w.bench.clone();
    wait_until("the load run", || bench.runs(true).len() == 1).await;
    // The lock never answered: the test runs without it, and says so.
    assert!(h.status.borrow().awake_lock_missing);

    // Once the test is over it does not say it any more.
    w.bench.hold_loads.store(false, Ordering::SeqCst);
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    wait_until("the status forgets it", || {
        !h.status.borrow().awake_lock_missing
    })
    .await;
    h.close().await;
}

/// A test the user asked for runs its held loads without the awake lock,
/// which never answered; the status says so.
async fn running_without_the_lock() -> (World, crate::support::ExecHarness) {
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let awake = Arc::new(SlowAwake::default());
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, awake.clone()));
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let h = w.rig.spawn(parts);
    wait_until("a deferred trial waits", || h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    let bench = w.bench.clone();
    wait_until("the load run", || bench.runs(true).len() == 1).await;
    assert!(h.status.borrow().awake_lock_missing);
    (w, h)
}

#[tokio::test]
async fn a_stop_ends_the_word_that_the_awake_lock_was_given_up() {
    let (_w, h) = running_without_the_lock().await;
    h.send(Command::Stop).await;
    wait_until("stopped", || h.status.borrow().stage == Stage::Stopped).await;
    assert!(!h.status.borrow().awake_lock_missing);
    h.close().await;
}

#[tokio::test]
async fn a_start_ends_the_word_that_the_awake_lock_was_given_up() {
    // The start waits for the load that runs, and the trial it cut short is
    // tried again in normal use, with no test of ours: the status must not
    // go on saying the computer may sleep during the loads.
    let (w, h) = running_without_the_lock().await;
    h.send(Command::Start {
        goal: aituner_schema::Goal::CoolQuiet,
        test_mode: aituner_schema::TestMode::NormalUse,
    })
    .await;
    w.bench.hold_loads.store(false, Ordering::SeqCst);
    wait_until("the status forgets it", || {
        !h.status.borrow().awake_lock_missing
    })
    .await;
    h.close().await;
}
