//! A trial in normal use passes only with enough use: what is judged by an
//! idle computer is not evidence. The simulated clock runs all of it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::testing::FakeProvider;
use aituner_ai::{BoxFuture, ConsultReason, TrialOutcome};
use aituner_brain::{
    BenchError, BenchRun, CancelToken, Clock, IdleGate, ManualClock, Observation, Session,
    TestBench,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{Stage, TestMode, WaitReason};

use crate::executor::{C0, Parts, Rig, START_MS, decision, outcomes, until};
use crate::support::{ExecHarness, FakeActivity, FakeAwake, ScriptedBench, SimHwd};
use crate::trial::{consulting, goal_set, planned, with_trial};
use crate::usage::{FakeUse, MINUTE, Reading};

/// A bench whose runs take the time they are meant to on the simulated clock:
/// a run with a load of ours moves the clock itself, one without waits for
/// whoever watches the computer meanwhile to move it.
pub(crate) struct TimedBench {
    inner: ScriptedBench,
    clock: Arc<ManualClock>,
    started: Arc<Mutex<Vec<BenchRun>>>,
    /// Errors that the next look at the log finds, whenever they happened.
    next_look: Arc<Mutex<Vec<KernelError>>>,
    /// From this many runs without a load of ours on, such a run lasts until
    /// it is cancelled or this is cleared.
    hold_watching_after: Arc<Mutex<Option<usize>>>,
    /// While set, a run with a load of ours lasts until it is cancelled.
    hold_loads: Arc<AtomicBool>,
    /// From this many runs with a load of ours on, such a run lasts until it
    /// is cancelled or this is cleared.
    hold_loads_after: Arc<Mutex<Option<usize>>>,
}

/// What a test keeps of a [`TimedBench`] after handing it away.
#[derive(Clone)]
pub(crate) struct BenchHandles {
    pub(crate) started: Arc<Mutex<Vec<BenchRun>>>,
    pub(crate) log: Arc<Mutex<Vec<KernelError>>>,
    pub(crate) next_look: Arc<Mutex<Vec<KernelError>>>,
    pub(crate) hold_watching_after: Arc<Mutex<Option<usize>>>,
    pub(crate) hold_loads: Arc<AtomicBool>,
    pub(crate) hold_loads_after: Arc<Mutex<Option<usize>>>,
}

impl BenchHandles {
    /// The runs begun so far with (`true`) or without a load of ours.
    pub(crate) fn runs(&self, load: bool) -> Vec<BenchRun> {
        let mut runs = self.started.lock().unwrap().clone();
        runs.retain(|run| run.load == load);
        runs
    }
}

impl TimedBench {
    pub(crate) fn new(clock: &Arc<ManualClock>) -> (Self, BenchHandles) {
        let inner = ScriptedBench::new(Vec::new());
        let started: Arc<Mutex<Vec<BenchRun>>> = Arc::default();
        let next_look: Arc<Mutex<Vec<KernelError>>> = Arc::default();
        let hold_watching_after: Arc<Mutex<Option<usize>>> = Arc::default();
        let hold_loads = Arc::new(AtomicBool::new(false));
        let hold_loads_after: Arc<Mutex<Option<usize>>> = Arc::default();
        let handles = BenchHandles {
            started: started.clone(),
            log: inner.log(),
            next_look: next_look.clone(),
            hold_watching_after: hold_watching_after.clone(),
            hold_loads: hold_loads.clone(),
            hold_loads_after: hold_loads_after.clone(),
        };
        let bench = Self {
            inner,
            clock: clock.clone(),
            started,
            next_look,
            hold_watching_after,
            hold_loads,
            hold_loads_after,
        };
        (bench, handles)
    }
}

impl TestBench for TimedBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(async move {
            let (number, load_number) = {
                let mut started = self.started.lock().unwrap();
                started.push(run.clone());
                let obs = started.iter().filter(|r| !r.load).count();
                let loads = started.iter().filter(|r| r.load).count();
                (obs, loads)
            };
            let end = self.clock.now_unix_ms() + u64::try_from(run.duration.as_millis()).unwrap();
            let held = || {
                if run.load {
                    self.hold_loads.load(Ordering::SeqCst)
                        || self
                            .hold_loads_after
                            .lock()
                            .unwrap()
                            .is_some_and(|after| load_number > after)
                } else {
                    self.hold_watching_after
                        .lock()
                        .unwrap()
                        .is_some_and(|after| number > after)
                }
            };
            while (held() || self.clock.now_unix_ms() < end) && cancel.reason().is_none() {
                if run.load && !held() {
                    self.clock.advance(Duration::from_secs(60));
                }
                tokio::task::yield_now().await;
            }
            self.inner.run(run, cancel).await
        })
    }

    fn errors_since<'a>(
        &'a mut self,
        since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        if let Some(error) = self.next_look.lock().unwrap().pop() {
            return Box::pin(async move { Ok(vec![error]) });
        }
        self.inner.errors_since(since_unix_ms)
    }
}

/// What the computer does in minute `n` after the start of the test.
pub(crate) type Use = Box<dyn Fn(u64) -> Reading + Send + Sync>;

/// A computer that is not used at all.
pub(crate) fn idle() -> Use {
    Box::new(|_| Reading::Idle)
}

/// A computer that is idle until `minute` and used from then on.
pub(crate) fn used_from(minute: u64) -> Use {
    Box::new(move |m| {
        if m < minute {
            Reading::Idle
        } else {
            Reading::Busy
        }
    })
}

/// A rig on simulated hardware with a saved session, a source of use that
/// reads `how`, and a bench of the kind above.
pub(crate) struct World {
    pub(crate) rig: Rig,
    pub(crate) hwd: SimHwd,
    pub(crate) bench: BenchHandles,
}

impl World {
    pub(crate) async fn new(model: FakeProvider, session: impl FnOnce(u64) -> Session) -> Self {
        let (rig, hwd) = Rig::new(model).await;
        let seq = goal_set(&hwd).await;
        rig.store().save_session(&session(seq)).unwrap();
        let (_, bench) = TimedBench::new(&rig.clock);
        World { rig, hwd, bench }
    }

    /// The parts of an executor over what is saved, with `how` for the use of
    /// the computer. `None`: it cannot be told.
    pub(crate) fn parts(&mut self, how: Option<Use>) -> Parts {
        let mut parts = self.rig.parts(&self.hwd);
        let (bench, handles) = TimedBench::new(&self.rig.clock);
        self.bench = handles;
        // Where nothing watches the computer, nothing moves the clock for a
        // run without a load of ours, so the plain scripted bench stands in.
        parts.bench = if how.is_some() {
            Box::new(bench)
        } else {
            Box::new(ScriptedBench::new(Vec::new()))
        };
        parts.cfg.max_calls_per_day = u32::MAX;
        parts.cpu_use = how.map(|how| {
            let source: Arc<dyn aituner_platform::CpuUsage> = FakeUse::new(&self.rig.clock, how);
            source
        });
        parts
    }

    /// Starts an executor over what is saved.
    pub(crate) fn spawn(&mut self, how: Option<Use>) -> ExecHarness {
        let parts = self.parts(how);
        self.rig.spawn(parts)
    }

    /// What the daemon keeps, and whether a candidate is on.
    pub(crate) async fn hardware(&self, knob: &str) -> (i32, bool) {
        let core = self.hwd.hwd.lock().await;
        let kept = core
            .knobs()
            .iter()
            .find(|k| k.spec.id.as_str() == knob)
            .map(|k| k.lkg)
            .unwrap();
        (kept, core.status().candidate_active)
    }

    pub(crate) fn outcomes(&self) -> Vec<(i32, TrialOutcome)> {
        crate::executor::outcomes(&self.rig)
    }

    /// Waits until the saved session satisfies `pred`.
    pub(crate) async fn until_saved(
        &self,
        h: &ExecHarness,
        pred: impl Fn(&Session) -> bool,
    ) -> Session {
        let wait = async {
            loop {
                if let Ok(Some(session)) = self.rig.store().load_session()
                    && pred(&session)
                {
                    return session;
                }
                assert!(!h.task.is_finished(), "the executor ended");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        match tokio::time::timeout(Duration::from_secs(30), wait).await {
            Ok(session) => session,
            Err(_) => {
                let saved = self.rig.session();
                panic!(
                    "the session does not reach the state: trial {:?}, deferred {:?}, \
                     outcomes {:?}, waiting {:?}, minutes {}",
                    saved.trial.map(|t| t.changes),
                    saved.deferred_trial.map(|t| t.changes),
                    self.outcomes(),
                    saved.waiting,
                    (self.rig.clock.now_unix_ms() - START_MS) / MINUTE,
                );
            }
        }
    }

    /// Waits until the daemon holds no candidate and the session needs none
    /// taken back.
    pub(crate) async fn until_clean(&self, h: &ExecHarness) {
        let wait = async {
            loop {
                let (_, on) = self.hardware(C0).await;
                let saved = self.rig.session();
                if !on && saved.candidate_cleanup.is_none() && saved.trial.is_none() {
                    return;
                }
                assert!(!h.task.is_finished(), "the executor ended");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .expect("the candidate is taken back");
    }
}

/// A trial of `-5` on core 0 waiting in the session, which is in normal use.
pub(crate) fn trial_of_minus_five(seq: u64) -> Session {
    with_trial(seq, &[(C0, -5)])
}

/// The same with `minutes` minutes of test.
pub(crate) fn trial_of_minutes(minutes: u32) -> impl FnOnce(u64) -> Session {
    move |seq| {
        let mut session = trial_of_minus_five(seq);
        session.plan.as_mut().unwrap().phases[0].test.patterns[0].minutes = minutes;
        session
    }
}

pub(crate) fn no_failure_points(rig: &Rig) -> bool {
    rig.store().failure_points().unwrap().is_empty()
}

#[tokio::test]
async fn an_unused_computer_extends_a_trial_and_then_defers_it_as_untested() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| {
        s.stage == Stage::Waiting && s.waiting == Some(WaitReason::TrialNeedsUse)
    })
    .await;
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;

    // Its minutes were over long before: it went on for the wait that is set,
    // with the candidate on the hardware, and was then taken back.
    let waited = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(waited >= 240, "{waited} minutes");
    assert!(session.trial.is_none());
    assert_eq!(
        session.deferred_trial.unwrap().changes[0].value,
        -5,
        "the deferred trial is the one that was tried"
    );
    // Not tested, and no failure: no failure point, the model may propose it
    // again.
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    assert!(no_failure_points(&w.rig));
    w.until_clean(&h).await;
    assert_eq!(w.hardware(C0).await, (0, false));
    // Nobody was asked, and no load of ours was run: it was watched as it was.
    assert!(w.rig.consults().is_empty());
    assert!(w.bench.runs(true).is_empty());
    // The trial's own run, then the wait in rounds of the asked 30 minutes.
    assert!(w.bench.runs(false).len() >= 9);
    h.close().await;
}

#[tokio::test]
async fn use_during_the_extension_lets_the_trial_pass() {
    // Idle for the first 40 minutes, used from then on.
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(used_from(40)));
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    assert_eq!(w.hardware(C0).await, (-5, false));
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::TrialPassed]);
    let waited = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    // Use began at minute 40; the wait is cut into rounds of the 30 minutes
    // the model asked for, and the use is taken up at the end of the round.
    assert!((45..=65).contains(&waited), "{waited} minutes");
    assert!(w.rig.session().deferred_trial.is_none());
    h.close().await;
}

#[tokio::test]
async fn enough_use_during_the_runs_passes_a_trial_without_waiting() {
    // Ten minutes of test on a busy computer: half of them are needed, and
    // five is the least.
    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(10)).await;
    let mut h = w.spawn(Some(used_from(0)));
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    let waited = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(waited <= 11, "{waited} minutes");
    h.close().await;
}

#[tokio::test]
async fn a_long_trial_needs_half_of_its_minutes_in_use() {
    // Forty minutes of test: twenty busy minutes are needed, not five. The
    // computer is used for the first eight of them only.
    let used_at_first: Use = Box::new(|m| if m < 8 { Reading::Busy } else { Reading::Idle });
    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(40)).await;
    let h = w.spawn(Some(used_at_first));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);

    // And with twenty of the forty it passes at the end of its minutes.
    h.close().await;
    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(40)).await;
    let half: Use = Box::new(|m| if m < 20 { Reading::Busy } else { Reading::Idle });
    let mut h = w.spawn(Some(half));
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Passed)]);
    let waited = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(waited <= 41, "{waited} minutes");
    h.close().await;
}

#[tokio::test]
async fn an_error_during_the_extension_fails_the_trial_as_always() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    // An hour into the extension the kernel logs a machine check.
    let clock = w.rig.clock.clone();
    let log = w.bench.log.clone();
    let wait = async {
        while clock.now_unix_ms() < START_MS + 60 * MINUTE {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .unwrap();
    log.lock().unwrap().push(KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: clock.now_unix_ms(),
        line: "mce".into(),
        cpu: None,
    });
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Mce)]);
    assert!(!no_failure_points(&w.rig));
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    assert!(w.rig.session().deferred_trial.is_none());
    h.close().await;
}

#[tokio::test]
async fn a_trial_is_judged_as_before_where_use_cannot_be_told_or_does_not_matter() {
    // No source of use; one that cannot be read; a phase with only GPU knobs;
    // and idle-only mode: each passes after its minutes on an unused computer.
    for case in ["none", "unreadable", "gpu", "idle_only"] {
        let knob = if case == "gpu" {
            "gpu.power_limit_w"
        } else {
            C0
        };
        let value = if case == "gpu" { 270 } else { -5 };
        let session = move |seq: u64| {
            let mut session = with_trial(seq, &[(knob, value)]);
            if case == "idle_only" {
                session.test_mode = TestMode::IdleOnly;
                session.plan.as_mut().unwrap().phases[0].test.mode = TestMode::IdleOnly;
            }
            session
        };
        let mut w = World::new(consulting(Vec::new()), session).await;
        let how: Option<Use> = match case {
            "none" => None,
            "unreadable" => Some(Box::new(|_| Reading::Unreadable)),
            _ => Some(idle()),
        };
        let mut parts = w.parts(how);
        if case == "idle_only" {
            let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
            parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
        }
        let mut h = w.rig.spawn(parts);
        until(&mut h, |_| w.rig.consults().len() == 1).await;
        assert_eq!(w.outcomes().len(), 1, "{case}");
        assert_eq!(w.outcomes()[0].1, TrialOutcome::Passed, "{case}");
        assert!(w.rig.session().deferred_trial.is_none(), "{case}");
        h.close().await;
    }
}

#[tokio::test]
async fn a_fan_trial_on_an_unused_computer_is_gated_like_a_cpu_one() {
    use crate::support::{Cooling, FAN, SimHwdOptions};
    let options = SimHwdOptions {
        cooling: Some(Cooling::default()),
        ..SimHwdOptions::default()
    };
    let (rig, hwd) = Rig::with_hardware(consulting(Vec::new()), options).await;
    let seq = goal_set(&hwd).await;
    let mut session = planned(seq, &[FAN]);
    session.trial = with_trial(seq, &[(FAN, 120)]).trial;
    rig.store().save_session(&session).unwrap();
    let (_, bench) = TimedBench::new(&rig.clock);
    let mut world = World { rig, hwd, bench };
    let h = world.spawn(Some(idle()));
    world.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    let seen = crate::executor::outcomes(&world.rig);
    assert_eq!(seen, [(120, TrialOutcome::Untested)]);
    h.close().await;
}

#[tokio::test]
async fn the_status_says_a_trial_waits_for_use_while_it_is_extended() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| {
        s.stage == Stage::Waiting && s.waiting == Some(WaitReason::TrialNeedsUse)
    })
    .await;
    // The candidate is on the hardware while it waits.
    let session = w
        .until_saved(&h, |s| {
            s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
        })
        .await;
    assert!(session.deferred_trial.is_none());
    assert!(w.hardware(C0).await.1);
    h.close().await;
}

#[tokio::test]
async fn a_stop_during_the_extension_takes_the_candidate_back_at_once() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
    h.send(aituner_brain::Command::Stop).await;
    until(&mut h, |s| s.stage == Stage::Stopped).await;
    w.until_clean(&h).await;

    let session = w.rig.session();
    assert!(session.user_stopped);
    assert!(session.deferred_trial.is_none());
    assert_eq!(w.hardware(C0).await, (0, false));
    // The trial did not end by itself: nothing is recorded about it.
    assert!(w.outcomes().is_empty());
    let waited = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(waited < 240, "{waited} minutes");
    h.close().await;
}

#[tokio::test]
async fn a_restart_during_the_extension_records_the_trial_as_interrupted() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
    w.until_saved(&h, |s| {
        s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
    })
    .await;
    // The brain goes down without a word, the candidate stays on.
    h.task.abort();
    let _ = (&mut h.task).await;
    assert!(w.hardware(C0).await.1);

    let second = w.spawn(Some(idle()));
    w.until_clean(&second).await;
    assert_eq!(w.hardware(C0).await, (0, false));
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Interrupted)]);
    assert!(no_failure_points(&w.rig));
    second.close().await;
}

/// The reasons of the consultations that were made.
fn consulted(w: &World) -> Vec<Vec<ConsultReason>> {
    w.rig.consults().into_iter().map(|c| c.reasons).collect()
}

/// A kernel error that the next look at the log finds.
fn logged_now(w: &World) {
    w.bench.next_look.lock().unwrap().push(KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: w.rig.clock.now_unix_ms(),
        line: "mce".into(),
        cpu: None,
    });
}

#[tokio::test]
async fn a_deferred_trial_is_tried_again_by_itself_when_the_computer_is_used() {
    // Idle for five hours, used from then on: the trial was put off after
    // four, and is tried again once ten busy minutes have come together,
    // without anybody being asked.
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(used_from(300)));
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Passed)]
    );
    // The only question is the one after the trial that passed.
    assert_eq!(consulted(&w), [[ConsultReason::TrialPassed]]);
    let times: Vec<u64> = w
        .rig
        .store()
        .trials()
        .unwrap()
        .iter()
        .map(|t| (t.at_unix_ms - START_MS) / MINUTE)
        .collect();
    assert!(times[0] >= 240, "{times:?}");
    // Ten busy minutes after minute 300, then the trial's own use, taken up
    // at the end of a round of the wait (30 minutes).
    assert!((310..=345).contains(&times[1]), "{times:?}");
    assert!(w.rig.session().deferred_trial.is_none());
    assert_eq!(w.hardware(C0).await, (-5, false));
    h.close().await;
}

#[tokio::test]
async fn a_restart_while_deferred_keeps_the_trial_and_it_still_goes_on_use() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    h.close().await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    // Still deferred as the store has it.
    assert!(w.rig.session().deferred_trial.is_some());

    // A new brain, on a computer that is used from now on.
    let now = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    let mut second = w.spawn(Some(used_from(now)));
    until(&mut second, |_| w.rig.consults().len() == 1).await;
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-5, TrialOutcome::Passed)]
    );
    second.close().await;
}

#[tokio::test]
async fn the_status_of_a_deferred_trial_is_that_it_needs_use() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    // Held for hours, and it says what it waits for: the trial, not only the
    // consultation.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let status = h.status.borrow().clone();
    assert_eq!(status.stage, Stage::Waiting);
    assert_eq!(status.waiting, Some(WaitReason::TrialNeedsUse));
    h.close().await;
}

#[tokio::test]
async fn an_error_while_deferred_is_told_to_the_model_at_once_with_the_deferred_trial() {
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    logged_now(&w);
    let before = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    until(&mut h, |_| w.rig.consults().len() == 1).await;

    let told = &w.rig.consults()[0];
    assert_eq!(told.reasons, [ConsultReason::ErrorEvent]);
    // It is told what was put off, and that it was not tested.
    assert_eq!(told.deferred_trial.len(), 1);
    assert_eq!(told.deferred_trial[0].value, -5);
    assert!(
        told.history
            .iter()
            .any(|t| t.value == -5 && t.outcome == TrialOutcome::Untested),
        "{:?}",
        told.history
    );
    // Within the interval the model asked for, whatever the wait for use.
    let after = (w.rig.clock.now_unix_ms() - START_MS) / MINUTE;
    assert!(after - before <= 35, "{before} -> {after}");
    h.close().await;
}

#[tokio::test]
async fn an_event_of_the_daemon_and_a_new_goal_consult_at_once_while_deferred() {
    use crate::support::CountingHwd;
    use aituner_schema::{EventKind, Goal};
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut parts = w.parts(Some(idle()));
    let counting = Arc::new(CountingHwd::new(parts.hwd.clone()));
    parts.hwd = counting.clone();
    let mut h = w.rig.spawn(parts);
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    counting.inject_event(EventKind::BootLoopGuardTripped);
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);

    // A new goal drops the plan and asks at once; the old trial is gone.
    h.send(aituner_brain::Command::Start {
        goal: Goal::CoolPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    until(&mut h, |_| {
        !w.rig.consults().is_empty() && w.rig.plans() >= 1
    })
    .await;
    assert!(w.rig.session().deferred_trial.is_none());
    h.close().await;
}

#[tokio::test]
async fn a_new_decision_replaces_a_deferred_trial() {
    // The model, asked about an error, proposes another value.
    let model = consulting(vec![crate::trial::act(-4)]);
    let mut w = World::new(model, trial_of_minus_five).await;
    let h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    logged_now(&w);
    // The new one is tried, finds no use and is put off in its turn.
    w.until_saved(&h, |s| {
        s.deferred_trial
            .as_ref()
            .is_some_and(|t| t.changes[0].value == -4)
    })
    .await;
    assert_eq!(
        w.outcomes(),
        [(-5, TrialOutcome::Untested), (-4, TrialOutcome::Untested)]
    );
    assert_eq!(w.rig.consults().len(), 1);
    h.close().await;
}

#[tokio::test]
async fn a_decision_that_proposes_nothing_leaves_the_deferred_trial_and_one_that_finishes_its_knob_drops_it()
 {
    // Nothing proposed: it stays and is tried when the computer is used.
    let nothing = consulting(vec![Ok(decision("[]", ""))]);
    let mut w = World::new(nothing, trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    logged_now(&w);
    until(&mut h, |_| w.rig.consults().len() == 1).await;
    let _ = h.status.borrow_and_update();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(w.rig.session().deferred_trial.is_some());
    h.close().await;

    // The knob finished where it is: nothing is left to try.
    let finish = consulting(vec![Ok(decision(
        "[]",
        &format!(r#","mark_done":[{{"knob":"{C0}","final":0}}]"#),
    ))]);
    let mut w = World::new(finish, trial_of_minus_five).await;
    let h = w.spawn(Some(idle()));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    w.until_clean(&h).await;
    logged_now(&w);
    w.until_saved(&h, |s| {
        s.deferred_trial.is_none() && s.done_knobs.len() == 1
    })
    .await;
    h.close().await;
}

/// A model that proposes five steps further down from what is kept every time
/// it is asked, as long as the knob goes.
fn stepping_down() -> FakeProvider {
    FakeProvider::responder(|request| {
        if request.purpose == aituner_ai::Purpose::Plan {
            return crate::executor::good_model(request);
        }
        let context = crate::executor::consult_of(request);
        let kept = context
            .knobs
            .iter()
            .find(|k| k.spec.id.as_str() == C0)
            .unwrap();
        let next = kept.lkg - 5;
        if next < kept.effective_min {
            return Ok(decision("[]", ""));
        }
        Ok(decision(&format!("[{}]", crate::trial::set(C0, next)), ""))
    })
}

#[tokio::test]
async fn an_idle_computer_no_longer_makes_the_model_propose_again_and_again() {
    // The same model, a day on a computer that nobody uses. Where use cannot
    // be told the trials pass after their minutes as before, and every one of
    // them ends in a paid consultation; where use can be told and there is
    // none, the first trial is put off and nothing is asked again.
    let mut counts = Vec::new();
    for how in [None, Some(idle())] {
        let measured = how.is_some();
        let (rig, hwd) = Rig::new(stepping_down()).await;
        let mut w = World {
            bench: TimedBench::new(&rig.clock).1,
            rig,
            hwd,
        };
        let h = w.spawn(how);
        h.send(crate::executor::START).await;
        let end = START_MS + 25 * 60 * MINUTE;
        let wait = async {
            while w.rig.clock.now_unix_ms() < end {
                assert!(!h.task.is_finished(), "the executor ended");
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .unwrap();
        h.close().await;
        let questions = w.rig.consults().len();
        let passed = outcomes(&w.rig)
            .iter()
            .filter(|(_, o)| *o == TrialOutcome::Passed)
            .count();
        eprintln!(
            "idle computer, 24 h, use {}: {questions} consultations, {passed} trials passed",
            if measured { "measured" } else { "not measured" }
        );
        counts.push((questions, passed));
    }
    let (unmeasured, measured) = (counts[0], counts[1]);
    assert!(unmeasured.0 >= 6, "{counts:?}");
    assert_eq!(measured.1, 0, "{counts:?}");
    assert_eq!(measured.0, 1, "{counts:?}");
}

#[tokio::test]
async fn a_sleep_during_the_wait_puts_the_trial_off_without_asking_anyone() {
    // The computer sleeps under the candidate and the daemon takes it back.
    // Its own minutes were clean: nothing was learnt about the values, so the
    // trial is put off as untested, and no paid question follows.
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
    w.until_saved(&h, |s| {
        s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
    })
    .await;
    w.hwd
        .hwd
        .lock()
        .await
        .revert_to_lkg(aituner_schema::RevertReason::Sleep)
        .unwrap();
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;

    assert_eq!(session.deferred_trial.unwrap().changes[0].value, -5);
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    assert!(no_failure_points(&w.rig));
    w.until_clean(&h).await;
    assert_eq!(w.hardware(C0).await, (0, false));
    // Nobody is asked, now or later: the wait is for use.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(w.rig.consults().is_empty());
    h.close().await;
}

#[tokio::test]
async fn the_daemon_taking_the_candidate_back_for_another_reason_is_recorded_as_interrupted() {
    // The heartbeat is lost: the daemon puts the kept values back. The trial
    // is neither passed nor put off; it is recorded as interrupted, and the
    // model is told.
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let mut h = w.spawn(Some(idle()));
    until(&mut h, |s| s.waiting == Some(WaitReason::TrialNeedsUse)).await;
    w.until_saved(&h, |s| {
        s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
    })
    .await;
    w.hwd
        .hwd
        .lock()
        .await
        .revert_to_lkg(aituner_schema::RevertReason::HeartbeatLost)
        .unwrap();
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Interrupted)]);
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::Interrupted]);
    assert!(w.rig.session().deferred_trial.is_none());
    assert_eq!(w.hardware(C0).await, (0, false));
    h.close().await;
}

#[tokio::test]
async fn a_trial_made_by_finishing_another_knob_replaces_the_deferred_one() {
    // Two knobs in the plan; a trial of the first was put off. The model, told
    // of an error, finishes the second knob at a value that is not kept: that
    // is a trial, and it replaces the one that was put off. A session never
    // holds a pending and a deferred trial at once.
    const C1: &str = "cpu.co.core1";
    let finish = consulting(vec![Ok(decision(
        "[]",
        &format!(r#","mark_done":[{{"knob":"{C1}","final":-3}}]"#),
    ))]);
    let mut w = World::new(finish, |seq| Session {
        pending_reasons: vec![ConsultReason::ErrorEvent],
        deferred_trial: with_trial(seq, &[(C0, -5)]).trial,
        ..planned(seq, &[C0, C1])
    })
    .await;
    let parts = w.parts(Some(idle()));
    // The trial of the second knob is held at its first run.
    *w.bench.hold_watching_after.lock().unwrap() = Some(0);
    let h = w.rig.spawn(parts);
    let session = w
        .until_saved(&h, |s| {
            s.trial.as_ref().is_some_and(|t| t.candidate_id.is_some())
        })
        .await;
    assert_eq!(session.trial.unwrap().changes[0].knob.as_str(), C1);
    assert!(
        session.deferred_trial.is_none(),
        "{:?}",
        session.deferred_trial
    );

    // It gets no use and is put off in its turn: the first one is not back.
    *w.bench.hold_watching_after.lock().unwrap() = None;
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    assert_eq!(session.deferred_trial.unwrap().changes[0].knob.as_str(), C1);
    assert_eq!(w.outcomes(), [(-3, TrialOutcome::Untested)]);
    h.close().await;
}

/// A trial of 120 minutes on an idle computer, held in the first slice of its
/// wait for use (its own runs are over). Waits until the slice has begun.
async fn held_in_the_wait() -> (World, ExecHarness) {
    let mut w = World::new(consulting(Vec::new()), trial_of_minutes(120)).await;
    let parts = w.parts(Some(idle()));
    *w.bench.hold_watching_after.lock().unwrap() = Some(1);
    let h = w.rig.spawn(parts);
    let bench = w.bench.clone();
    let wait = async {
        while bench.runs(false).len() < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("the wait for use begins");
    (w, h)
}

#[tokio::test]
async fn a_start_during_the_wait_for_use_is_taken_up_at_once() {
    // A new goal while a long trial waits for use: nothing is being tested,
    // so the candidate does not stay on until the end of a slice.
    let (w, h) = held_in_the_wait().await;
    assert!(w.hardware(C0).await.1);
    h.send(aituner_brain::Command::Start {
        goal: aituner_schema::Goal::CoolPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    let wait = async {
        while w.hardware(C0).await.1
            || w.rig.session().goal != aituner_schema::Goal::CoolPerformance
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("the candidate is taken back and the goal taken up");
    assert!(w.rig.session().trial.is_none());
    h.close().await;
}

#[tokio::test]
async fn an_error_logged_during_the_wait_is_taken_up_within_the_asked_interval() {
    let (w, h) = held_in_the_wait().await;
    // Logged as the wait begins: after the trial's own 120 minutes and the
    // minute that follows. (The clock itself has run on meanwhile.)
    let applied = w.rig.session().trial.unwrap().applied_ms.unwrap();
    let logged = applied + 121 * MINUTE;
    w.bench.log.lock().unwrap().push(KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: logged,
        line: "mce".into(),
        cpu: None,
    });
    *w.bench.hold_watching_after.lock().unwrap() = None;
    let mut h = h;
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Mce)]);
    let at = w.rig.store().trials().unwrap()[0].at_unix_ms;
    let late = (at - logged) / MINUTE;
    // The model asked to be consulted every 30 minutes.
    assert!(late <= 31, "{late} minutes");
    assert_eq!(w.rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    h.close().await;
}

#[tokio::test]
async fn one_failed_reading_at_the_end_of_a_round_does_not_pass_a_trial() {
    // The use cannot be read at the very moment a round of the wait ends, and
    // at no other. A reading that failed once says nothing about the use: the
    // wait goes on, and the trial is put off at its end.
    let once: Use = Box::new(|m| {
        if m == 31 {
            Reading::Unreadable
        } else {
            Reading::Idle
        }
    });
    let mut w = World::new(consulting(Vec::new()), trial_of_minus_five).await;
    let h = w.spawn(Some(once));
    w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    assert_eq!(w.outcomes(), [(-5, TrialOutcome::Untested)]);
    h.close().await;
}

#[tokio::test]
async fn a_load_that_never_touched_the_tuned_core_refuses_the_trial_in_idle_only_mode() {
    // The phase loads core 1 only; the trial tunes core 0. In idle-only mode
    // that is a test of nothing: the value is not applied, it is not recorded
    // as passed (or as untested: the cause is the plan), and the model is
    // told the reason.
    let session = |seq: u64| {
        let mut session = with_trial(seq, &[(C0, -5)]);
        session.test_mode = TestMode::IdleOnly;
        let phase = &mut session.plan.as_mut().unwrap().phases[0];
        phase.test.mode = TestMode::IdleOnly;
        phase.test.patterns = vec![aituner_schema::PlannedPattern {
            kind: aituner_schema::PatternKind::CpuSingleCoreLight,
            core: aituner_schema::CoreSelector::One(1),
            minutes: 1,
            period_ms: None,
        }];
        session
    };
    let mut w = World::new(consulting(Vec::new()), session).await;
    let mut parts = w.parts(Some(idle()));
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let mut h = w.rig.spawn(parts);
    until(&mut h, |_| !w.rig.consults().is_empty()).await;

    assert!(w.outcomes().is_empty(), "{:?}", w.outcomes());
    assert!(no_failure_points(&w.rig));
    assert_eq!(w.hardware(C0).await, (0, false));
    assert!(w.bench.runs(true).is_empty());
    let told = &w.rig.consults()[0];
    assert_eq!(told.reasons, [ConsultReason::Rejected]);
    assert!(
        matches!(
            told.rejections[0],
            aituner_ai::Rejected::Action {
                reason: aituner_ai::RejectReason::NoLoadOnCore,
                ..
            }
        ),
        "{:?}",
        told.rejections
    );
    h.close().await;
}

/// An idle-only session over core 0 whose phase loads core 1 only.
fn idle_only_loading_the_other_core(seq: u64) -> Session {
    let mut session = planned(seq, &[C0]);
    session.test_mode = TestMode::IdleOnly;
    session.next_consult_minutes = Some(30);
    let phase = &mut session.plan.as_mut().unwrap().phases[0];
    phase.test.mode = TestMode::IdleOnly;
    phase.test.patterns = vec![aituner_schema::PlannedPattern {
        kind: aituner_schema::PatternKind::CpuSingleCoreLight,
        core: aituner_schema::CoreSelector::One(1),
        minutes: 1,
        period_ms: None,
    }];
    session
}

#[tokio::test]
async fn a_plan_that_never_loads_the_tuned_core_does_not_make_the_model_ask_for_ever() {
    // P7: idle-only, the phase loads core 1, the model keeps proposing a value
    // for core 0. Each answer is refused for its reason, and the wait between
    // consultations backs off as the pace says.
    let mut w = World::new(stepping_down(), idle_only_loading_the_other_core).await;
    let mut parts = w.parts(Some(idle()));
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let h = w.rig.spawn(parts);
    let end = START_MS + 24 * 60 * MINUTE;
    let wait = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .unwrap();
    h.close().await;

    let consults = w.rig.consults();
    eprintln!(
        "idle_only, a phase that never loads the tuned core, 24 h: {} consultations, {} outcomes recorded",
        consults.len(),
        w.outcomes().len()
    );
    // At most as the pace allows: 3 quick repeats and then a growing wait.
    assert!(consults.len() <= 14, "{}", consults.len());
    // Nothing was tried, so nothing is recorded: not as untested either.
    assert!(w.outcomes().is_empty(), "{:?}", w.outcomes());
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(w.hardware(C0).await, (0, false));
    // The model is told why, with the reason that says it.
    let told = consults.iter().skip(1).any(|c| {
        c.rejections.iter().any(|r| {
            matches!(
                r,
                aituner_ai::Rejected::Action {
                    reason: aituner_ai::RejectReason::NoLoadOnCore,
                    ..
                }
            )
        })
    });
    assert!(told, "{:?}", consults.last().map(|c| &c.rejections));
}
