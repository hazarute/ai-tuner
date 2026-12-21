//! Per-core evidence for Curve Optimizer trials in normal use.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{BoxFuture, ConsultReason, RejectReason, Rejected, TrialOutcome};
use aituner_brain::{
    ActivitySource, AwakeLock, BenchError, BenchRun, CancelToken, Clock, Command, IdleGate,
    Observation, Session, TestBench,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind, PlatformError};
use aituner_schema::{
    ApiError, CoreSelector, Goal, PatternKind, PlannedPattern, RevertReason, Stage, TestMode,
    WaitReason,
};
use tokio::sync::mpsc;

use crate::executor::{C0, Parts, START_MS, decision, until};
use crate::support::{CountingHwd, FakeActivity, FakeAwake};
use crate::testnow::deferred_of_minus_five;
use crate::trial::{consulting, with_trial};
use crate::untested::{World, idle, no_failure_points, trial_of_minus_five, trial_of_minutes};
use crate::usage::{MINUTE, Reading};

const C1: &str = "cpu.co.core1";
const IDLE: Activity = Activity::Idle { since_unix_ms: 1 };

pub(crate) fn away_for_good(mut parts: Parts) -> (Parts, Arc<FakeActivity>, Arc<FakeAwake>) {
    let user = Arc::new(FakeActivity::new(IDLE));
    let awake = Arc::new(FakeAwake::default());
    parts.gate = Some(IdleGate::new(user.clone(), awake.clone()));
    (parts, user, awake)
}

pub(crate) fn deferred_lacking(seq: u64) -> Session {
    let mut session = deferred_of_minus_five(seq);
    let deferred = session.deferred_trial.as_mut().unwrap();
    deferred.lacking_cores = Some(vec![0]);
    deferred.lacking_whole = Some(false);
    session
}

async fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let wait = async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .unwrap_or_else(|_| panic!("not reached: {what}"));
}

struct FlakyAwake {
    fail: AtomicBool,
    attempts: AtomicUsize,
    inner: FakeAwake,
}

impl AwakeLock for FlakyAwake {
    fn acquire<'a>(
        &'a self,
        why: &'a str,
    ) -> aituner_ai::BoxFuture<'a, Result<Box<dyn Send>, PlatformError>> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Box::pin(async { Err(PlatformError::Io("refused".into())) });
        }
        self.inner.acquire(why)
    }
}

#[tokio::test]
async fn use_on_other_cores_does_not_pass_a_trial_of_a_core_it_never_touched() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    // Whole computer busy via core 3 (logical CPUs 3 and 11) until just past
    // the 240-minute wait, then idle so nothing restarts or consults after.
    let h = w.spawn(Some(Box::new(|m| {
        if m < 250 {
            Reading::BusyOn(&[3, 11])
        } else {
            Reading::Idle
        }
    })));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;

    let waited = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(waited >= 240, "{waited} minutes");
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![0]));
    assert!(no_failure_points(&w.rig));
    assert!(w.rig.consults().is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    h.close().await;
}

#[tokio::test]
async fn use_on_the_tuned_core_passes_the_trial() {
    for cpu in [&[0u32][..], &[8u32][..]] {
        let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
        let mut h = w.spawn(Some(Box::new(move |_| Reading::BusyOn(cpu))));
        until(&mut h, |_| w.rig.consults().len() == 1).await;

        assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)], "{cpu:?}");
        assert_eq!(
            w.rig.consults()[0].reasons,
            [ConsultReason::TrialPassed],
            "{cpu:?}"
        );
        assert_eq!(w.hardware(C0).await, (-5, false), "{cpu:?}");
        h.close().await;
    }
}

#[tokio::test]
async fn a_core_needs_its_own_share_of_the_trials_minutes() {
    // A 30-minute trial needs max(5, 15) = 15 busy minutes on core 0.
    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(30)).await;
    let h = w.spawn(Some(Box::new(|m| {
        if m < 10 {
            Reading::BusyOn(&[0])
        } else if m < 250 {
            Reading::BusyOn(&[3, 11])
        } else {
            Reading::Idle
        }
    })));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![0]));
    h.close().await;

    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(30)).await;
    let mut h = w.spawn(Some(Box::new(|m| {
        if m < 20 {
            Reading::BusyOn(&[0])
        } else {
            Reading::BusyOn(&[3, 11])
        }
    })));
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    h.close().await;
}

#[tokio::test]
async fn a_trial_over_two_cores_needs_evidence_on_both() {
    const C1: &str = "cpu.co.core1";
    let both = |seq| with_trial(seq, &[(C0, -5), (C1, -5)]);

    let mut w = World::new(consulting(Vec::new()), both).await;
    let h = w.spawn(Some(Box::new(|m| {
        if m < 250 {
            Reading::BusyOn(&[0])
        } else {
            Reading::Idle
        }
    })));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![1]));
    h.close().await;

    let mut w = World::new(consulting(Vec::new()), both).await;
    let mut h = w.spawn(Some(Box::new(|_| Reading::BusyOn(&[0, 1]))));
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Passed), (-5, TrialOutcome::Passed)]
    );
    h.close().await;
}

#[tokio::test]
async fn a_source_that_gives_no_cpu_shares_judges_by_the_whole_computer_as_before() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(Box::new(|_| Reading::BusyWholeOnly)));
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.hardware(C0).await, (-5, false));
    h.close().await;
}

#[tokio::test]
async fn an_idle_computer_gets_the_lacking_core_loaded_and_the_trial_passes() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (parts, _user, awake) = away_for_good(w.parts(Some(idle())));
    let mut h = w.rig.spawn(parts);
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    let loads = w.bench.runs(true);
    assert!(!loads.is_empty());
    assert!(loads.iter().all(|r| r.cpu == Some(0)), "{loads:?}");
    assert!(awake.taken() >= 1);
    assert_eq!(awake.held(), 0);
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    assert_eq!(w.hardware(C0).await, (-5, false));
    let loaded: Vec<_> = w
        .rig
        .store()
        .windows_since(0, 100)
        .unwrap()
        .into_iter()
        .filter(|win| win.load)
        .collect();
    assert!(!loaded.is_empty());
    assert!(
        loaded.iter().all(|win| win.core_busy_minutes.is_empty()),
        "{loaded:?}"
    );
    h.close().await;
}

#[tokio::test]
async fn the_idle_test_loads_only_the_cores_that_lack_evidence() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        let mut deferred = s.trial.take().unwrap();
        deferred.lacking_cores = Some(vec![1]);
        deferred.lacking_whole = Some(false);
        s.deferred_trial = Some(deferred);
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    let mut h = w.rig.spawn(parts);
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    let loads = w.bench.runs(true);
    assert!(!loads.is_empty());
    assert!(loads.iter().all(|r| r.cpu == Some(1)), "{loads:?}");
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Passed), (-5, TrialOutcome::Passed)]
    );
    h.close().await;
}

#[tokio::test]
async fn a_phase_without_a_single_core_pattern_gets_a_heavy_load_for_five_or_more_minutes() {
    for (pattern_min, expected_min) in [(3u32, 5u64), (12u32, 12u64)] {
        let session = move |seq| {
            let mut s = deferred_lacking(seq);
            s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
                kind: PatternKind::Idle,
                core: CoreSelector::All,
                minutes: pattern_min,
                period_ms: None,
            }];
            s
        };
        let mut w = World::new(consulting(Vec::new()), session).await;
        let (parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
        let mut h = w.rig.spawn(parts);
        until(&mut h, |_| w.rig.consults().len() == 1).await;

        let loads = w.bench.runs(true);
        assert_eq!(loads.len(), 1, "{loads:?}");
        assert_eq!(loads[0].kind, PatternKind::CpuSingleCoreHeavy);
        assert_eq!(loads[0].cpu, Some(0));
        assert_eq!(loads[0].duration, Duration::from_secs(expected_min * 60));
        h.close().await;
    }
}

#[tokio::test]
async fn the_phase_pattern_is_used_when_it_names_the_core() {
    let session = |seq| {
        let mut s = deferred_lacking(seq);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreHeavy,
            core: CoreSelector::One(0),
            minutes: 2,
            period_ms: None,
        }];
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    let mut h = w.rig.spawn(parts);
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    let loads = w.bench.runs(true);
    assert_eq!(loads.len(), 1, "{loads:?}");
    assert_eq!(loads[0].kind, PatternKind::CpuSingleCoreHeavy);
    assert_eq!(loads[0].cpu, Some(0));
    assert_eq!(loads[0].duration, Duration::from_secs(120));
    h.close().await;
}

#[tokio::test]
async fn a_user_who_comes_back_stops_the_idle_test_and_the_trial_stays_deferred() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (parts, user, awake) = away_for_good(w.parts(Some(idle())));
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let h = w.rig.spawn(parts);

    for round in 1..=5 {
        let bench = w.bench.clone();
        wait_until("load started", || bench.runs(true).len() >= round).await;
        user.set(Activity::Active);
        let session = w
            .until_saved(&h, |s| s.deferred_trial.is_some() && s.trial.is_none())
            .await;
        w.until_clean(&h).await;
        assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![0]));
        assert_eq!(w.outcomes().len(), round);
        assert!(
            w.outcomes()
                .iter()
                .all(|(_, o)| *o == TrialOutcome::Untested),
            "{:?}",
            w.outcomes()
        );
        assert!(no_failure_points(&w.rig));
        assert!(w.rig.consults().is_empty());
        assert_eq!(awake.held(), 0);
        if round < 5 {
            user.set(IDLE);
        }
    }
    h.close().await;
}

#[tokio::test]
async fn a_core_whose_load_finished_before_the_user_came_back_stays_proven() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        s.deferred_trial = s.trial.take();
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, user, _awake) = away_for_good(w.parts(Some(idle())));
    *w.bench.hold_loads_after.lock().unwrap() = Some(1);
    let mut h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("second load started", || bench.runs(true).len() >= 2).await;
    user.set(Activity::Active);
    let saved = w
        .until_saved(&h, |s| s.deferred_trial.is_some() && s.trial.is_none())
        .await;
    w.until_clean(&h).await;

    assert_eq!(saved.deferred_trial.unwrap().lacking_cores, Some(vec![1]));
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Untested)]
    );
    assert!(w.rig.consults().is_empty());

    let before = w.bench.runs(true).len();
    *w.bench.hold_loads_after.lock().unwrap() = None;
    user.set(IDLE);
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    let after = &w.bench.runs(true)[before..];
    assert!(!after.is_empty());
    assert!(after.iter().all(|r| r.cpu == Some(1)), "{after:?}");
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    h.close().await;
}

#[tokio::test]
async fn a_sleep_during_the_idle_test_defers_the_trial_and_asks_nobody() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        s.deferred_trial = s.trial.take();
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    *w.bench.hold_loads_after.lock().unwrap() = Some(1);
    let h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("second load started", || bench.runs(true).len() >= 2).await;
    w.until_saved(&h, |s| {
        s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
    })
    .await;
    w.hwd
        .hwd
        .lock()
        .await
        .revert_to_lkg(RevertReason::Sleep)
        .unwrap();
    let saved = w
        .until_saved(&h, |s| s.deferred_trial.is_some() && s.trial.is_none())
        .await;
    w.until_clean(&h).await;

    assert_eq!(saved.deferred_trial.unwrap().lacking_cores, Some(vec![1]));
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Untested)]
    );
    assert!(no_failure_points(&w.rig));
    let loads_at_sleep = w.bench.runs(true).len();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(w.rig.consults().is_empty());
    assert_eq!(w.bench.runs(true).len(), loads_at_sleep);
    h.close().await;
}

#[tokio::test]
async fn a_restart_during_the_idle_test_keeps_the_trial_deferred_as_untested() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        s.deferred_trial = s.trial.take();
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    *w.bench.hold_loads_after.lock().unwrap() = Some(1);
    let mut h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("second load started", || bench.runs(true).len() >= 2).await;
    w.until_saved(&h, |s| {
        s.trial
            .as_ref()
            .is_some_and(|t| t.idle_test && t.lacking_cores == Some(vec![1]))
    })
    .await;
    h.task.abort();
    let _ = (&mut h.task).await;
    assert!(w.hardware(C0).await.1);

    let mut parts2 = w.parts(Some(idle()));
    parts2.gate = Some(IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Active)),
        Arc::new(FakeAwake::default()),
    ));
    let h2 = w.rig.spawn(parts2);
    w.until_clean(&h2).await;

    assert_eq!(w.hardware(C0).await, (0, false));
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Untested)]
    );
    let saved = w.rig.session();
    assert_eq!(saved.deferred_trial.unwrap().lacking_cores, Some(vec![1]));
    assert!(w.rig.consults().is_empty());
    assert!(no_failure_points(&w.rig));
    h2.close().await;
}

#[tokio::test]
async fn a_source_without_per_cpu_figures_does_not_run_an_idle_test() {
    let busy = Arc::new(AtomicBool::new(false));
    let flag = busy.clone();
    let model = consulting(
        (0..50)
            .map(|_| Ok(decision("[]", r#","next_consult_minutes":30"#)))
            .collect(),
    );
    let mut w = World::new(model, deferred_lacking).await;
    let how: crate::untested::Use = Box::new(move |_| {
        if flag.load(Ordering::SeqCst) {
            Reading::BusyWholeOnly
        } else {
            Reading::IdleWholeOnly
        }
    });
    let (parts, _user, _awake) = away_for_good(w.parts(Some(how)));
    let mut h = w.rig.spawn(parts);

    let end = START_MS + 180 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("180 minutes idle whole-only");
    assert!(w.rig.session().deferred_trial.is_some());
    assert!(w.bench.runs(true).is_empty());
    assert!(w.rig.consults().is_empty());

    busy.store(true, Ordering::SeqCst);
    until(&mut h, |_| !w.outcomes().is_empty()).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert!(w.bench.runs(true).is_empty());
    h.close().await;
}

#[tokio::test]
async fn an_awake_lock_refusal_puts_the_idle_test_back_until_the_user_is_seen() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let mut parts = w.parts(Some(idle()));
    let user = Arc::new(FakeActivity::new(IDLE));
    let awake = Arc::new(FlakyAwake {
        fail: AtomicBool::new(true),
        attempts: AtomicUsize::new(0),
        inner: FakeAwake::default(),
    });
    parts.gate = Some(IdleGate::new(user.clone(), awake.clone()));
    let mut h = w.rig.spawn(parts);

    wait_until("trial returned to deferred after lock refusal", || {
        let s = w.rig.session();
        awake.attempts.load(Ordering::SeqCst) >= 1
            && s.deferred_trial.is_some()
            && s.trial.is_none()
            && h.status.borrow().waiting == Some(WaitReason::TrialNeedsUse)
            && h.status.borrow().idle_test_after_return
    })
    .await;
    assert!(w.bench.runs(true).is_empty());
    assert!(w.outcomes().is_empty());

    // Lock recovers, but user has not been seen Active yet: still held.
    awake.fail.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(awake.inner.taken(), 0);

    // The user is there until the brain has seen them. A run that starts is no
    // sign of that: the step it belongs to may have looked before they came.
    user.set(Activity::Active);
    until(&mut h, |s| {
        !s.idle_test_after_return && s.idle_test_for_trial
    })
    .await;
    user.set(IDLE);
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert!(!w.bench.runs(true).is_empty());
    h.close().await;
}

#[tokio::test]
async fn use_that_comes_first_restarts_without_a_load() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let mut parts = w.parts(Some(Box::new(|m| {
        if !(10..200).contains(&m) {
            Reading::BusyOn(&[0])
        } else {
            Reading::Idle
        }
    })));
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user.clone(), Arc::new(FakeAwake::default())));
    let mut h = w.rig.spawn(parts);

    w.until_saved(&h, |s| {
        s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
    })
    .await;
    user.set(IDLE);
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    h.close().await;
}

#[tokio::test]
async fn no_idle_gate_leaves_use_and_test_now() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let mut h = w.spawn(Some(idle()));
    let end = START_MS + 180 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("180 minutes without gate");
    assert!(w.rig.session().deferred_trial.is_some());
    assert!(w.bench.runs(true).is_empty());

    h.send(Command::TestNow).await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert!(!h.status.borrow().idle_test_possible);
    h.close().await;
}

#[tokio::test]
async fn a_stop_during_the_idle_test_takes_the_candidate_back() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (parts, _user, awake) = away_for_good(w.parts(Some(idle())));
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let mut h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("load started", || !bench.runs(true).is_empty()).await;
    h.send(Command::Stop).await;
    until(&mut h, |s| s.stage == Stage::Stopped).await;
    w.until_clean(&h).await;

    assert_eq!(w.hardware(C0).await, (0, false));
    assert!(w.rig.consults().is_empty());
    assert!(w.outcomes().is_empty());
    assert!(w.rig.session().deferred_trial.is_some());
    assert_eq!(awake.held(), 0);
    h.close().await;
}

#[tokio::test]
async fn a_stop_during_the_idle_test_keeps_finished_cores_proven() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        s.deferred_trial = s.trial.take();
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, _user, awake) = away_for_good(w.parts(Some(idle())));
    *w.bench.hold_loads_after.lock().unwrap() = Some(1);
    let mut h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("second load started", || bench.runs(true).len() >= 2).await;
    w.until_saved(&h, |s| {
        s.trial
            .as_ref()
            .is_some_and(|t| t.idle_test && t.lacking_cores == Some(vec![1]))
    })
    .await;
    h.send(Command::Stop).await;
    until(&mut h, |s| s.stage == Stage::Stopped).await;
    w.until_clean(&h).await;

    assert_eq!(w.hardware(C0).await, (0, false));
    assert!(w.rig.consults().is_empty());
    assert!(w.outcomes().is_empty());
    assert_eq!(awake.held(), 0);
    assert_eq!(
        w.rig.session().deferred_trial.unwrap().lacking_cores,
        Some(vec![1])
    );
    h.close().await;
}

#[tokio::test]
async fn a_single_failed_read_after_a_trial_does_not_pass_it_on_other_cores() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(10)).await;
    let h = w.spawn(Some(Box::new(|m| {
        if m == 9 || m == 10 {
            Reading::Unreadable
        } else if m < 250 {
            Reading::BusyOn(&[3, 11])
        } else {
            Reading::Idle
        }
    })));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    assert_eq!(session.deferred_trial.unwrap().lacking_cores, Some(vec![0]));
    assert!(w.rig.consults().is_empty());
    h.close().await;
}

#[tokio::test]
async fn a_deferred_trial_with_an_active_user_stays_waiting_for_use() {
    let model = consulting(
        (0..50)
            .map(|_| Ok(decision("[]", r#","next_consult_minutes":30"#)))
            .collect(),
    );
    let mut w = World::new(model, deferred_lacking).await;
    let mut parts = w.parts(Some(Box::new(|_| Reading::BusyOn(&[3, 11]))));
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let h = w.rig.spawn(parts);

    // Let several simulated minutes pass past the minute-1 WholeOrPerCore wake.
    let target = START_MS + 5 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < target {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("5 simulated minutes pass");

    let status = h.status.borrow().clone();
    assert_eq!(status.stage, Stage::Waiting);
    assert_eq!(status.waiting, Some(WaitReason::TrialNeedsUse));
    assert!(w.bench.runs(false).len() >= 2, "{:?}", w.bench.runs(false));
    assert!(w.rig.consults().is_empty());
    h.close().await;
}

#[tokio::test]
async fn a_start_during_the_idle_test_defers_it_without_an_error() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (parts, _user, awake) = away_for_good(w.parts(Some(idle())));
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let mut h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("load started", || !bench.runs(true).is_empty()).await;
    w.until_saved(&h, |s| {
        s.trial
            .as_ref()
            .is_some_and(|t| t.idle_test && t.candidate_id.is_some())
    })
    .await;

    h.send(Command::Start {
        goal: Goal::CoolQuiet,
        test_mode: TestMode::NormalUse,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    w.bench.hold_loads.store(false, Ordering::SeqCst);
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Passed)]
    );
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    assert_eq!(awake.held(), 0);
    h.close().await;
}

#[tokio::test]
async fn a_clean_reboot_with_a_thermal_trip_during_an_idle_test_fails_it_not_defers_it() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5)]);
        let trial = s.trial.as_mut().unwrap();
        trial.idle_test = true;
        trial.applied_ms = Some(START_MS);
        trial.applied_boot = Some("boot-1".into());
        trial.candidate_id = Some("cand-1".into());
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let mut parts = w.parts(Some(idle()));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    counting.inject_event(aituner_schema::EventKind::ThermalTrip {
        metric: "cpu.tdie_c".parse().unwrap(),
        value_c: 98.0,
        limit_c: 95.0,
        cooling: Default::default(),
    });
    parts.hwd = counting;
    let mut bench = crate::support::ScriptedBench::new(Vec::new());
    bench.set_boot("boot-2");
    parts.bench = Box::new(bench);
    let mut h = w.rig.spawn(parts);
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Thermal)]);
    assert!(w.rig.session().deferred_trial.is_none());
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::Thermal]);
    h.close().await;
}

#[tokio::test]
async fn the_value_rules_of_normal_use_still_hold_during_the_idle_test() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (mut parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    counting.pretend_real_hardware();
    parts.hwd = counting.clone();
    let mut h = w.rig.spawn(parts);
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(counting.count("apply_candidate"), 0);
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::Rejected]);
    assert!(
        w.rig.consults()[0].rejections.iter().any(|r| matches!(
            r,
            Rejected::Action {
                reason: RejectReason::CoNeedsTestLoad,
                ..
            }
        )),
        "{:?}",
        w.rig.consults()[0].rejections
    );
    h.close().await;
}

#[tokio::test]
async fn a_vanished_activity_source_does_not_make_the_idle_test_spin() {
    struct VanishedIdle;
    impl ActivitySource for VanishedIdle {
        fn subscribe(&self) -> tokio::sync::watch::Receiver<Activity> {
            tokio::sync::watch::channel(IDLE).1
        }
    }
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let mut parts = w.parts(Some(idle()));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    parts.hwd = counting.clone();
    let awake = Arc::new(FakeAwake::default());
    parts.gate = Some(IdleGate::new(Arc::new(VanishedIdle), awake.clone()));
    let h = w.rig.spawn(parts);

    let end = START_MS + 360 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .expect("six simulated hours without spinning");

    assert!(counting.count("apply_candidate") <= 1);
    assert!(awake.taken() <= 2);
    assert!(w.rig.consults().is_empty());
    assert!(w.rig.session().deferred_trial.is_some());
    h.close().await;
}

#[tokio::test]
async fn a_user_back_before_the_apply_puts_the_trial_back_and_the_rounds_go_on() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (mut parts, user, _awake) = away_for_good(w.parts(Some(idle())));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    counting.set_refusing("apply_candidate", ApiError::Sleeping);
    parts.hwd = counting.clone();
    let h = w.rig.spawn(parts);

    wait_until("apply tried once", || {
        counting.count("apply_candidate") >= 1
    })
    .await;
    user.set(Activity::Active);
    w.until_saved(&h, |s| s.deferred_trial.is_some() && s.trial.is_none())
        .await;
    let applies_after_return = counting.count("apply_candidate");
    let obs_after_return = w.bench.runs(false).len();
    assert!(w.outcomes().is_empty());
    assert_eq!(h.status.borrow().stage, Stage::Waiting);
    assert_eq!(h.status.borrow().waiting, Some(WaitReason::TrialNeedsUse));

    let bench = w.bench.clone();
    wait_until("observation rounds go on", || {
        bench.runs(false).len() >= obs_after_return + 2
    })
    .await;
    assert_eq!(counting.count("apply_candidate"), applies_after_return);
    h.close().await;
}

#[tokio::test]
async fn a_new_trial_after_a_cut_idle_test_is_judged_by_use() {
    let busy = Arc::new(AtomicBool::new(false));
    let flag = busy.clone();
    let model = consulting(vec![crate::trial::act(-3)]);
    let mut w = World::new(model, deferred_lacking).await;
    let how: crate::untested::Use = Box::new(move |_| {
        if flag.load(Ordering::SeqCst) {
            Reading::BusyOn(&[0])
        } else {
            Reading::Idle
        }
    });
    let (parts, user, _awake) = away_for_good(w.parts(Some(how)));
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let mut h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("first load started", || !bench.runs(true).is_empty()).await;
    user.set(Activity::Active);
    w.until_saved(&h, |s| s.deferred_trial.is_some() && s.trial.is_none())
        .await;
    w.until_clean(&h).await;
    let loads_at_cut = w.bench.runs(true).len();

    w.bench.hold_loads.store(false, Ordering::SeqCst);
    busy.store(true, Ordering::SeqCst);
    w.bench.next_look.lock().unwrap().push(KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: w.rig.clock.now_unix_ms(),
        line: "mce".into(),
        cpu: None,
    });
    until(&mut h, |_| {
        w.outcomes()
            .iter()
            .any(|(v, o)| *v == -3 && *o == TrialOutcome::Passed)
    })
    .await;
    assert_eq!(w.bench.runs(true).len(), loads_at_cut);
    h.close().await;
}

#[tokio::test]
async fn the_windows_of_a_trial_carry_the_busy_minutes_of_the_tuned_cores() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(Box::new(|_| Reading::BusyOn(&[0]))));
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    let windows = w.rig.store().windows_since(0, 100).unwrap();
    let obs: Vec<_> = windows.iter().filter(|win| !win.load).collect();
    assert!(
        obs.iter().any(|win| win
            .core_busy_minutes
            .iter()
            .any(|cb| cb.core == 0 && cb.minutes > 0)),
        "{obs:?}"
    );
    let sent = &w.rig.consults()[0].windows;
    assert!(
        sent.iter().any(|win| matches!(
            win,
            aituner_ai::WindowBrief::Observation(o)
                if o.core_busy_minutes.iter().any(|cb| cb.core == 0 && cb.minutes > 0)
        )),
        "{sent:?}"
    );
    assert!(
        windows
            .iter()
            .filter(|win| win.load)
            .all(|win| win.core_busy_minutes.is_empty())
    );
    h.close().await;
}

#[tokio::test]
async fn the_status_says_whether_the_brain_can_test_while_you_are_away() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    let h = w.rig.spawn(parts);
    wait_until("idle_test_possible true", || {
        h.status.borrow().idle_test_possible
    })
    .await;
    assert!(h.status.borrow().idle_test_possible);
    h.close().await;

    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
    assert!(!h.status.borrow().idle_test_possible);
    h.close().await;
}

#[tokio::test]
async fn use_on_other_cores_does_not_restart_a_deferred_trial() {
    let model = consulting(
        (0..50)
            .map(|_| Ok(decision("[]", r#","next_consult_minutes":30"#)))
            .collect(),
    );
    let mut w = World::new(model, deferred_lacking).await;
    let h = w.spawn(Some(Box::new(|_| Reading::BusyOn(&[3, 11]))));
    let end = START_MS + 180 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("180 simulated minutes pass");

    let session = w.rig.session();
    assert!(session.deferred_trial.is_some());
    assert!(session.trial.is_none());
    assert!(w.outcomes().is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    for consult in w.rig.consults() {
        assert_eq!(consult.reasons, [ConsultReason::Scheduled]);
    }
    let obs = w.bench.runs(false).len();
    assert!(obs <= 18, "too many observation runs: {obs}");
    h.close().await;
}

#[tokio::test]
async fn ten_busy_minutes_on_its_core_restart_it_and_it_then_passes() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let mut h = w.spawn(Some(Box::new(|m| {
        if m < 20 {
            Reading::Idle
        } else {
            Reading::BusyOn(&[0])
        }
    })));
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    let elapsed = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!((30..=75).contains(&elapsed), "elapsed {elapsed} minutes");
    assert_eq!(w.hardware(C0).await, (-5, false));
    h.close().await;
}

#[tokio::test]
async fn a_user_returning_during_restart_deferred_knobs_does_not_apply_as_normal_trial() {
    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (mut parts, user, _awake) = away_for_good(w.parts(Some(idle())));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    let knobs_calls = Arc::new(AtomicUsize::new(0));
    let user_hook = user.clone();
    let calls_hook = knobs_calls.clone();
    // Call 1 is `wait_until_consult` at minute 0; call 2 is `restart_deferred`
    // after `WholeOrPerCore` wakes at minute 1.
    counting.on_call(
        "knobs",
        Box::new(move || {
            if calls_hook.fetch_add(1, Ordering::SeqCst) == 1 {
                user_hook.set(Activity::Active);
            }
        }),
    );
    parts.hwd = counting.clone();
    let h = w.rig.spawn(parts);

    wait_until("knobs called in restart_deferred", || {
        counting.count("knobs") >= 2
    })
    .await;
    let target = START_MS + 5 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < target {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("5 simulated minutes pass");

    assert_eq!(counting.count("apply_candidate"), 0);
    assert!(w.rig.session().deferred_trial.is_some());
    assert!(w.rig.session().trial.is_none());
    assert!(w.outcomes().is_empty());
    h.close().await;
}

#[tokio::test]
async fn giving_way_after_last_lacking_core_load_preserves_lacking_cores() {
    struct StartDuringClear {
        inner: Box<dyn TestBench>,
        bench: crate::untested::BenchHandles,
        tx: Arc<Mutex<Option<mpsc::WeakSender<Command>>>>,
        sent: Arc<AtomicBool>,
    }

    impl TestBench for StartDuringClear {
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
            if !self.sent.load(Ordering::SeqCst)
                && !self.bench.runs(true).is_empty()
                && !self.sent.swap(true, Ordering::SeqCst)
                && let Some(weak) = self.tx.lock().unwrap().as_ref()
                && let Some(tx) = weak.upgrade()
            {
                let _ = tx.try_send(Command::Start {
                    goal: Goal::CoolQuiet,
                    test_mode: TestMode::NormalUse,
                });
            }
            self.inner.errors_since(since_unix_ms)
        }

        fn boot_id(&self) -> Option<String> {
            self.inner.boot_id()
        }
    }

    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (mut parts, user, _awake) = away_for_good(w.parts(Some(idle())));
    let tx_slot: Arc<Mutex<Option<mpsc::WeakSender<Command>>>> = Arc::default();
    let sent = Arc::new(AtomicBool::new(false));
    parts.bench = Box::new(StartDuringClear {
        inner: parts.bench,
        bench: w.bench.clone(),
        tx: tx_slot.clone(),
        sent: sent.clone(),
    });
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    let user_hook = user.clone();
    counting.on_call(
        "set_goal",
        Box::new(move || {
            user_hook.set(Activity::Active);
        }),
    );
    parts.hwd = counting;
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let h = w.rig.spawn(parts);
    *tx_slot.lock().unwrap() = Some(h.commands.downgrade());
    wait_until("idle test load started", || !w.bench.runs(true).is_empty()).await;
    w.until_saved(&h, |s| {
        s.trial
            .as_ref()
            .is_some_and(|t| t.idle_test && t.candidate_id.is_some())
    })
    .await;
    w.bench.hold_loads.store(false, Ordering::SeqCst);

    wait_until("Start sent during clear_of_errors", || {
        sent.load(Ordering::SeqCst)
    })
    .await;
    let saved = w
        .until_saved(&h, |s| s.deferred_trial.is_some() && s.trial.is_none())
        .await;
    w.until_clean(&h).await;

    let deferred = saved.deferred_trial.unwrap();
    assert_eq!(deferred.lacking_cores, Some(vec![0]));
    assert_eq!(deferred.lacking_whole, Some(false));
    h.close().await;
}

#[tokio::test]
async fn a_scheduled_consult_keeps_accumulated_core_busy_minutes_for_a_deferred_trial() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        let mut deferred = s.trial.take().unwrap();
        deferred.lacking_cores = Some(vec![0, 1]);
        deferred.lacking_whole = Some(false);
        s.deferred_trial = Some(deferred);
        s
    };
    let model = consulting(vec![Ok(decision("[]", r#","next_consult_minutes":30"#))]);
    let mut w = World::new(model, session).await;
    let mut h = w.spawn(Some(Box::new(|m| {
        if m < 10 {
            Reading::BusyOn(&[0])
        } else if m < 19 {
            Reading::BusyOn(&[1])
        } else if m < 30 {
            Reading::Idle
        } else if m < 31 {
            Reading::BusyOn(&[1])
        } else if m < 60 {
            Reading::BusyOn(&[0, 1])
        } else {
            Reading::Idle
        }
    })));
    until(&mut h, |_| w.rig.consults().len() == 2).await;

    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::Scheduled]);
    assert_eq!(w.rig.consults()[1].reasons, [ConsultReason::TrialPassed]);
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Passed), (-5, TrialOutcome::Passed)]
    );
    let elapsed = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(elapsed < 65, "elapsed {elapsed} minutes");
    h.close().await;
}

#[tokio::test]
async fn a_two_core_deferred_trial_restarts_only_when_both_lacking_cores_get_use() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        let mut deferred = s.trial.take().unwrap();
        deferred.lacking_cores = Some(vec![0, 1]);
        deferred.lacking_whole = Some(false);
        s.deferred_trial = Some(deferred);
        s
    };
    let model = consulting(vec![Ok(decision("[]", r#","next_consult_minutes":30"#))]);
    let mut w = World::new(model, session).await;
    let phase2 = Arc::new(AtomicBool::new(false));
    let phase2_read = phase2.clone();
    let start_p2 = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let start_p2_read = start_p2.clone();
    let mut h = w.spawn(Some(Box::new(move |m| {
        if !phase2_read.load(Ordering::SeqCst) {
            if m < 20 {
                Reading::BusyOn(&[0])
            } else {
                Reading::Idle
            }
        } else {
            let s = start_p2_read.load(Ordering::SeqCst);
            if m < s + 10 {
                Reading::BusyOn(&[1])
            } else {
                Reading::BusyOn(&[0, 1])
            }
        }
    })));

    let target = START_MS + 25 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < target {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("25 simulated minutes pass");

    assert!(w.rig.session().deferred_trial.is_some());
    assert!(w.rig.session().trial.is_none());
    assert!(w.outcomes().is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    assert_eq!(w.hardware(C1).await, (0, false));

    let current_min = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    start_p2.store(current_min, Ordering::SeqCst);
    phase2.store(true, Ordering::SeqCst);
    until(&mut h, |_| {
        w.rig
            .consults()
            .iter()
            .any(|c| c.reasons == [ConsultReason::TrialPassed])
    })
    .await;

    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Passed), (-5, TrialOutcome::Passed)]
    );
    assert_eq!(w.hardware(C0).await, (-5, false));
    assert_eq!(w.hardware(C1).await, (-5, false));
    h.close().await;
}

#[tokio::test]
async fn monitoring_with_blocked_model_and_idle_deferred_trial_does_not_spin() {
    let model = aituner_ai::testing::FakeProvider::responder(|_| Err(aituner_ai::AiError::Auth));
    let session = |seq| {
        let mut s = deferred_lacking(seq);
        s.phase_index = s.plan.as_ref().unwrap().phases.len();
        s.co_recheck = true;
        s.pending_reasons = vec![ConsultReason::ErrorEvent];
        s.next_consult_minutes = Some(60);
        s
    };
    let mut w = World::new(model, session).await;
    let (mut parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    parts.hwd = counting.clone();
    let h = w.rig.spawn(parts);

    let end = START_MS + 6 * 60 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(15), wait)
        .await
        .expect("6 simulated hours pass without busy loop");

    let status = h.status.borrow().clone();
    // At most ~1 reconcile + 1 check/cleanup per 60-minute round over 6 hours,
    // comfortably below 4/hour vs thousands/sec in a busy loop.
    assert!(
        counting.count("status") <= 24,
        "status called {} times, waiting={:?}, stage={:?}",
        counting.count("status"),
        status.waiting,
        status.stage
    );
    assert_eq!(counting.count("apply_candidate"), 0);
    assert_eq!(status.stage, Stage::Waiting, "status: {status:?}");
    assert_eq!(
        status.waiting,
        Some(WaitReason::ProviderRefused),
        "status: {status:?}"
    );
    assert!(status.trial_waits, "status: {status:?}");
    assert!(!status.idle_test_for_trial, "status: {status:?}");
    h.close().await;
}

#[tokio::test]
async fn blocked_model_recovery_returns_to_idle_test_eligible_and_runs_idle_test() {
    let refuse = Arc::new(AtomicBool::new(true));
    let refuse_read = refuse.clone();
    let model = aituner_ai::testing::FakeProvider::responder(move |_| {
        if refuse_read.load(Ordering::SeqCst) {
            Err(aituner_ai::AiError::Auth)
        } else {
            Ok(decision("[]", r#","next_consult_minutes":60"#))
        }
    });
    let session = |seq| {
        let mut s = deferred_lacking(seq);
        s.phase_index = s.plan.as_ref().unwrap().phases.len();
        s.co_recheck = true;
        s.pending_reasons = vec![ConsultReason::ErrorEvent];
        s.next_consult_minutes = Some(60);
        s
    };
    let mut w = World::new(model, session).await;
    let mut parts = w.parts(Some(idle()));
    let user = Arc::new(FakeActivity::new(Activity::Active));
    let awake = Arc::new(FakeAwake::default());
    parts.gate = Some(IdleGate::new(user.clone(), awake));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    parts.hwd = counting.clone();
    let mut h = w.rig.spawn(parts);

    let end = START_MS + 2 * 60 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(15), wait)
        .await
        .expect("2 simulated hours pass while model is blocked");

    let status = h.status.borrow().clone();
    assert_eq!(status.stage, Stage::Waiting, "status: {status:?}");
    assert_eq!(
        status.waiting,
        Some(WaitReason::ProviderRefused),
        "status: {status:?}"
    );
    assert!(status.trial_waits, "status: {status:?}");
    assert!(!status.idle_test_for_trial, "status: {status:?}");
    assert_eq!(counting.count("apply_candidate"), 0);

    refuse.store(false, Ordering::SeqCst);
    h.commands
        .send(Command::Start {
            goal: Goal::CoolQuiet,
            test_mode: TestMode::NormalUse,
        })
        .await
        .unwrap();

    let recovered = until(&mut h, |s| {
        s.waiting == Some(WaitReason::TrialNeedsUse) && s.idle_test_for_trial
    })
    .await;
    assert!(recovered.idle_test_possible, "status: {recovered:?}");
    assert!(recovered.idle_test_for_trial, "status: {recovered:?}");

    user.set(IDLE);
    until(&mut h, |_| {
        w.rig
            .consults()
            .iter()
            .any(|c| c.reasons == [ConsultReason::TrialPassed])
    })
    .await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(
        w.rig.consults().last().unwrap().reasons,
        [ConsultReason::TrialPassed]
    );
    assert!(!w.bench.runs(true).is_empty());
    assert_eq!(w.hardware(C0).await, (-5, false));
    h.close().await;
}

#[tokio::test]
async fn monitoring_with_blocked_model_and_busy_core_does_not_wake_every_minute() {
    let model = aituner_ai::testing::FakeProvider::responder(|_| Err(aituner_ai::AiError::Auth));
    let session = |seq| {
        let mut s = deferred_lacking(seq);
        s.phase_index = s.plan.as_ref().unwrap().phases.len();
        s.co_recheck = true;
        s.pending_reasons = vec![ConsultReason::ErrorEvent];
        s.next_consult_minutes = Some(60);
        s
    };
    let mut w = World::new(model, session).await;
    let mut parts = w.parts(Some(Box::new(|_| Reading::BusyOn(&[0]))));
    let user = Arc::new(FakeActivity::new(Activity::Active));
    let awake = Arc::new(FakeAwake::default());
    parts.gate = Some(IdleGate::new(user, awake));
    let counting = Arc::new(CountingHwd::new(parts.hwd));
    parts.hwd = counting.clone();
    let h = w.rig.spawn(parts);

    let end = START_MS + 6 * 60 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(15), wait)
        .await
        .expect("6 simulated hours pass without waking every minute");

    let status = h.status.borrow().clone();
    // With the wake_for_use guard, 1 monitoring round per 60 minutes over 6
    // hours gives ~6 status calls; without it, wake_for_use wakes every 60
    // seconds after core 0 accumulates 10 busy minutes (~301 status calls).
    assert!(
        counting.count("status") <= 24,
        "status called {} times, waiting={:?}, stage={:?}",
        counting.count("status"),
        status.waiting,
        status.stage
    );
    assert_eq!(counting.count("apply_candidate"), 0);
    assert_eq!(status.stage, Stage::Waiting, "status: {status:?}");
    assert_eq!(
        status.waiting,
        Some(WaitReason::ProviderRefused),
        "status: {status:?}"
    );
    assert!(status.trial_waits, "status: {status:?}");
    assert!(!status.idle_test_for_trial, "status: {status:?}");
    h.close().await;
}

#[tokio::test]
async fn status_and_prompt_distinguish_all_three_idle_test_states() {
    use aituner_ai::{Purpose, testing::FakeProvider};

    async fn probe(
        label: &str,
        session_fn: impl FnOnce(u64) -> Session,
        use_reading: Reading,
        with_gate: bool,
    ) -> ((bool, bool), String) {
        let captured: Arc<Mutex<Option<String>>> = Arc::default();
        let cap = captured.clone();
        let model = FakeProvider::responder(move |req| {
            if req.purpose == Purpose::Decision {
                *cap.lock().unwrap() = Some(req.messages[0].content.clone());
            }
            Ok(decision("[]", r#","next_consult_minutes":60"#))
        });
        let mut w = World::new(model, session_fn).await;
        let how: crate::untested::Use = Box::new(move |_| use_reading);
        let mut parts = w.parts(Some(how));
        let _user_keep = if with_gate {
            let user = Arc::new(FakeActivity::new(Activity::Active));
            parts.gate = Some(IdleGate::new(user.clone(), Arc::new(FakeAwake::default())));
            Some(user)
        } else {
            None
        };
        let mut h = w.rig.spawn(parts);

        // Wait until the second observation starts so the first has finished
        // settling whether per-CPU shares exist and the status was republished.
        let bench = w.bench.clone();
        wait_until(&format!("{label}: observation ran"), || {
            bench.runs(false).len() >= 2
        })
        .await;
        until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
        let status_flags = {
            let st = h.status.borrow();
            (st.idle_test_possible, st.idle_test_for_trial)
        };

        // Trigger an immediate consultation while the trial stays deferred.
        w.bench.next_look.lock().unwrap().push(KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: w.rig.clock.now_unix_ms(),
            line: "mce".into(),
            cpu: None,
        });
        wait_until(&format!("{label}: consult prompt captured"), || {
            captured.lock().unwrap().is_some()
        })
        .await;
        let prompt = captured.lock().unwrap().clone().unwrap();
        h.close().await;
        (status_flags, prompt)
    }

    const WILL: &str = "will also test its lacking cores by itself";
    const NO_GATE: &str = "cannot tell when the user is away";
    const NOT_ELIGIBLE: &str = "will not test it by itself while the user is away";

    // Case 1: CO deferred trial + gate + per-CPU shares -> State A.
    let (flags, prompt) = probe("co+gate+per_cpu", deferred_lacking, Reading::Idle, true).await;
    assert_eq!(flags, (true, true), "co+gate+per_cpu");
    assert!(prompt.contains(WILL), "co+gate+per_cpu: {prompt}");
    assert!(!prompt.contains(NOT_ELIGIBLE), "co+gate+per_cpu: {prompt}");

    // Case 2: Non-CO deferred trial (cpu.boost_override_mhz) + gate -> State C.
    let non_co = |seq| {
        let mut s = with_trial(seq, &[("cpu.boost_override_mhz", 25)]);
        let mut deferred = s.trial.take().unwrap();
        deferred.lacking_cores = Some(Vec::new());
        deferred.lacking_whole = Some(true);
        s.deferred_trial = Some(deferred);
        s
    };
    let (flags, prompt) = probe("non_co+gate", non_co, Reading::Idle, true).await;
    assert_eq!(flags, (true, false), "non_co+gate");
    assert!(prompt.contains(NOT_ELIGIBLE), "non_co+gate: {prompt}");
    assert!(!prompt.contains(WILL), "non_co+gate: {prompt}");

    // Case 3: Whole-only source + CO deferred trial + gate -> State C.
    let (flags, prompt) = probe(
        "co+gate+whole_only",
        deferred_lacking,
        Reading::IdleWholeOnly,
        true,
    )
    .await;
    assert_eq!(flags, (true, false), "co+gate+whole_only");
    assert!(
        prompt.contains(NOT_ELIGIBLE),
        "co+gate+whole_only: {prompt}"
    );
    assert!(!prompt.contains(WILL), "co+gate+whole_only: {prompt}");

    // Case 4: Mixed CO + non-CO deferred trial still owing whole-computer use + gate -> State C.
    let mixed = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), ("cpu.boost_override_mhz", 25)]);
        let mut deferred = s.trial.take().unwrap();
        deferred.lacking_cores = Some(vec![0]);
        deferred.lacking_whole = Some(true);
        s.deferred_trial = Some(deferred);
        s
    };
    let (flags, prompt) = probe("mixed+gate", mixed, Reading::Idle, true).await;
    assert_eq!(flags, (true, false), "mixed+gate");
    assert!(prompt.contains(NOT_ELIGIBLE), "mixed+gate: {prompt}");
    assert!(!prompt.contains(WILL), "mixed+gate: {prompt}");

    // Case 5: CO deferred trial + no gate -> State B.
    let (flags, prompt) = probe("co+no_gate", deferred_lacking, Reading::Idle, false).await;
    assert_eq!(flags, (false, false), "co+no_gate");
    assert!(prompt.contains(NO_GATE), "co+no_gate: {prompt}");
    assert!(!prompt.contains(WILL), "co+no_gate: {prompt}");
    assert!(!prompt.contains(NOT_ELIGIBLE), "co+no_gate: {prompt}");
}

#[tokio::test]
async fn a_cut_after_the_last_lacking_core_reloads_it_on_the_next_idle_test() {
    struct StartDuringClear {
        inner: Box<dyn TestBench>,
        bench: crate::untested::BenchHandles,
        tx: Arc<Mutex<Option<mpsc::WeakSender<Command>>>>,
        sent: Arc<AtomicBool>,
    }

    impl TestBench for StartDuringClear {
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
            if !self.sent.load(Ordering::SeqCst)
                && !self.bench.runs(true).is_empty()
                && !self.sent.swap(true, Ordering::SeqCst)
                && let Some(weak) = self.tx.lock().unwrap().as_ref()
                && let Some(tx) = weak.upgrade()
            {
                let _ = tx.try_send(Command::Start {
                    goal: Goal::CoolQuiet,
                    test_mode: TestMode::NormalUse,
                });
            }
            self.inner.errors_since(since_unix_ms)
        }

        fn boot_id(&self) -> Option<String> {
            self.inner.boot_id()
        }
    }

    let mut w = World::new(consulting(Vec::new()), deferred_lacking).await;
    let (mut parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    let tx_slot: Arc<Mutex<Option<mpsc::WeakSender<Command>>>> = Arc::default();
    let sent = Arc::new(AtomicBool::new(false));
    parts.bench = Box::new(StartDuringClear {
        inner: parts.bench,
        bench: w.bench.clone(),
        tx: tx_slot.clone(),
        sent: sent.clone(),
    });
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let mut h = w.rig.spawn(parts);
    *tx_slot.lock().unwrap() = Some(h.commands.downgrade());

    wait_until("first idle test load started", || {
        !w.bench.runs(true).is_empty()
    })
    .await;
    w.until_saved(&h, |s| {
        s.trial
            .as_ref()
            .is_some_and(|t| t.idle_test && t.candidate_id.is_some())
    })
    .await;
    w.bench.hold_loads.store(false, Ordering::SeqCst);

    wait_until("Start sent during clear_of_errors", || {
        sent.load(Ordering::SeqCst)
    })
    .await;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    let loads = w.bench.runs(true);
    assert_eq!(loads.len(), 2, "{loads:?}");
    assert!(loads.iter().all(|r| r.cpu == Some(0)), "{loads:?}");
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Passed)]
    );
    assert_eq!(w.hardware(C0).await, (-5, false));
    let session = w.rig.session();
    assert!(session.deferred_trial.is_none());
    assert!(session.trial.is_none());
    h.close().await;
}

#[tokio::test]
async fn after_a_cut_idle_test_the_status_says_it_is_tested_again_once_you_return() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        s.deferred_trial = s.trial.take();
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, user, _awake) = away_for_good(w.parts(Some(idle())));
    *w.bench.hold_loads_after.lock().unwrap() = Some(1);
    let mut h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("second load started", || bench.runs(true).len() >= 2).await;
    w.until_saved(&h, |s| {
        s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
    })
    .await;
    w.hwd
        .hwd
        .lock()
        .await
        .revert_to_lkg(RevertReason::Sleep)
        .unwrap();
    w.until_saved(&h, |s| s.deferred_trial.is_some() && s.trial.is_none())
        .await;

    // The sleep holds new idle tests back until the user has been seen: the
    // status says so instead of saying the trial is never tested by itself.
    let held = until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
    assert!(held.idle_test_possible, "status: {held:?}");
    assert!(!held.idle_test_for_trial, "status: {held:?}");
    assert!(held.idle_test_after_return, "status: {held:?}");

    // Once the user is back, the trial is tested by itself again while away.
    user.set(Activity::Active);
    let back = until(&mut h, |s| {
        s.waiting == Some(WaitReason::TrialNeedsUse) && s.idle_test_for_trial
    })
    .await;
    assert!(!back.idle_test_after_return, "status: {back:?}");
    h.close().await;
}

#[tokio::test]
async fn an_idle_test_cut_by_closing_is_not_promised_again_at_once() {
    let session = |seq| {
        let mut s = with_trial(seq, &[(C0, -5), (C1, -5)]);
        s.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        s.deferred_trial = s.trial.take();
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let (parts, _user, _awake) = away_for_good(w.parts(Some(idle())));
    *w.bench.hold_loads_after.lock().unwrap() = Some(1);
    let h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    wait_until("second load started", || bench.runs(true).len() >= 2).await;
    w.until_saved(&h, |s| {
        s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
    })
    .await;

    // The user is still away when the brain is closed.
    let status = h.status.clone();
    h.close().await;

    let last = status.borrow().clone();
    assert_eq!(last.waiting, Some(WaitReason::TrialNeedsUse), "{last:?}");
    assert!(!last.idle_test_for_trial, "status: {last:?}");
    assert!(w.rig.session().deferred_trial.is_some());
}

#[tokio::test]
async fn a_trial_owing_whole_computer_use_is_promised_no_idle_test() {
    // A deferred trial still owing whole-computer use gets no idle test, and
    // with no idle test cut short nothing is promised after a return either.
    let session = |seq| {
        let mut s = deferred_lacking(seq);
        let deferred = s.deferred_trial.as_mut().unwrap();
        deferred.lacking_cores = Some(Vec::new());
        deferred.lacking_whole = Some(true);
        s
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let mut parts = w.parts(Some(idle()));
    parts.gate = Some(IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Active)),
        Arc::new(FakeAwake::default()),
    ));
    let mut h = w.rig.spawn(parts);
    let shown = until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
    assert!(!shown.idle_test_for_trial, "status: {shown:?}");
    assert!(!shown.idle_test_after_return, "status: {shown:?}");
    h.close().await;
}

#[tokio::test]
async fn a_trial_extended_on_the_hardware_is_promised_an_idle_test() {
    let user = Arc::new(FakeActivity::new(Activity::Active));
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    parts.gate = Some(IdleGate::new(user.clone(), Arc::new(FakeAwake::default())));
    let mut h = w.rig.spawn(parts);

    let shown = until(&mut h, |s| {
        s.waiting == Some(WaitReason::TrialNeedsUse) && s.idle_test_for_trial
    })
    .await;
    let session = w.rig.session();
    assert!(
        session.trial.is_some(),
        "the trial is still on the hardware"
    );
    assert!(session.deferred_trial.is_none());
    assert!(shown.trial_waits, "status: {shown:?}");
    assert!(!shown.idle_test_after_return, "status: {shown:?}");
    h.close().await;
}
