//! A limit trial and the re-test of the kept values come to an end over short
//! pauses of a user who is at the computer most of the day.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::{
    BoxFuture, ConsultContext, ConsultReason, EventBrief, TrialOutcome, WaitingTrialReturns,
    WindowBrief,
};
use aituner_brain::{
    ActivitySource, BenchRun, Clock, Command, FinishedRun, ManualClock, Returns, Session,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{Event, EventKind, Goal, PatternKind, RISK_TEXT_VERSION, TestMode};

use crate::chains::monitoring;
use crate::kept_gain::without_gain;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{
    FakeActivity, REAL_CO_CORES, REAL_PPT, REAL_TDC, RealHwdOptions, RunFault, restart_real_hwd,
};

const FACTORY: i32 = 1000;
const MINUTE: u64 = 60_000;

/// Six patterns of a minute, each of another kind or core.
const SIX: &str = r#"{"kind":"cpu_single_core_light","core":1,"minutes":1},
    {"kind":"cpu_single_core_light","core":2,"minutes":1},
    {"kind":"cpu_single_core_heavy","core":3,"minutes":1},
    {"kind":"cpu_single_core_heavy","core":4,"minutes":1},
    {"kind":"cpu_single_core_light","core":5,"minutes":1},
    {"kind":"cpu_transitions","core":6,"minutes":1}"#;
const SIX_KINDS: [(PatternKind, u32); 6] = [
    (PatternKind::CpuSingleCoreLight, 1),
    (PatternKind::CpuSingleCoreLight, 2),
    (PatternKind::CpuSingleCoreHeavy, 3),
    (PatternKind::CpuSingleCoreHeavy, 4),
    (PatternKind::CpuSingleCoreLight, 5),
    (PatternKind::CpuTransitions, 6),
];

/// A user who leaves the computer once an hour. `idle` are the minutes of the
/// hour from when it counts as idle until the user is back.
struct Hourly {
    clock: Arc<ManualClock>,
    user: Arc<FakeActivity>,
    began: u64,
    idle: (u64, u64),
}

impl Hourly {
    fn since_the_hour(&self) -> u64 {
        (self.clock.now_unix_ms() - self.began) % (60 * MINUTE)
    }

    /// The time left until the user is back, while the computer is idle.
    fn left(&self) -> Option<u64> {
        let at = self.since_the_hour();
        let (from, until) = (self.idle.0 * MINUTE, self.idle.1 * MINUTE);
        (from..until).contains(&at).then(|| until - at)
    }

    fn update(&self) {
        self.user.set(match self.left() {
            Some(_) => Activity::Idle { since_unix_ms: 1 },
            None => Activity::Active,
        });
    }

    /// The time until the user next leaves or comes back.
    fn until_change(&self) -> u64 {
        let at = self.since_the_hour();
        let changes = [self.idle.0, self.idle.1, 60 + self.idle.0];
        let next = changes.into_iter().map(|m| m * MINUTE).find(|&m| m > at);
        next.unwrap() - at
    }
}

impl Clock for Hourly {
    fn now_unix_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }

    fn awake_ms(&self) -> u64 {
        self.clock.awake_ms()
    }

    fn sleep(&self, d: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut left = u64::try_from(d.as_millis()).unwrap();
            loop {
                let step = left.min(self.until_change());
                self.clock.advance(Duration::from_millis(step));
                left -= step;
                self.update();
                tokio::task::yield_now().await;
                if left == 0 {
                    return;
                }
            }
        })
    }
}

/// Every run with a load that was not cut, and the power limit it was made at.
#[derive(Clone, Default)]
pub(crate) struct Finished(Arc<Mutex<Vec<(i32, BenchRun)>>>);

impl Finished {
    pub(crate) fn at(&self, ppt: i32) -> Vec<BenchRun> {
        let runs = self.0.lock().unwrap();
        let at = runs.iter().filter(|(limit, _)| *limit == ppt);
        at.map(|(_, run)| run.clone()).collect()
    }

    /// How often each of the six patterns was finished at `ppt`.
    fn patterns(&self, ppt: i32) -> Vec<usize> {
        let runs = self.at(ppt);
        let count = |(kind, cpu): (PatternKind, u32)| {
            let same = |r: &&BenchRun| r.kind == kind && r.cpu == Some(cpu);
            runs.iter().filter(same).count()
        };
        SIX_KINDS.into_iter().map(count).collect()
    }
}

/// Has the user of `scene` leave the computer every hour, idle for the given
/// minutes of it, and notes the runs that were finished.
fn hourly(scene: &mut Scene, idle: (u64, u64)) -> Finished {
    hourly_with(scene, idle, |_, _, _| None)
}

/// [`hourly`] with the faults of `extra`, which come before the user's return.
/// It gets the hour since the scene began, the run and the power limit.
fn hourly_with(
    scene: &mut Scene,
    idle: (u64, u64),
    mut extra: impl FnMut(u64, &BenchRun, i32) -> Option<RunFault> + Send + 'static,
) -> Finished {
    let time = Arc::new(Hourly {
        clock: scene.env.clock.clone(),
        user: scene.user.clone(),
        began: scene.env.clock.now_unix_ms(),
        idle,
    });
    time.update();
    let finished = Finished::default();
    let (seen, user) = (finished.clone(), time.clone());
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        if !run.load {
            return None;
        }
        let at = cpu.value_of(REAL_PPT);
        let hour = (user.clock.now_unix_ms() - user.began) / (60 * MINUTE);
        if let Some(fault) = extra(hour, run, at) {
            return Some(fault);
        }
        let left = Duration::from_millis(user.left().unwrap_or(0));
        if left < run.duration {
            user.user.set(Activity::Active);
            return Some(RunFault::ReturnedAfter(left));
        }
        seen.0.lock().unwrap().push((at, run.clone()));
        None
    }));
    scene.time = Some(time);
    finished
}

/// Nine minutes away in the hour: the computer counts as idle after five.
const NINE_MINUTES: (u64, u64) = (25, 29);
/// Idle for as long as the longest run that the program asks for over a core.
const FIVE_MINUTES: (u64, u64) = (25, 30);

/// A trial of a power limit of 900 W waits, in a phase over `knobs` that runs
/// `patterns`. No speed was measured yet.
async fn waiting_with(knobs: &[&str], patterns: &str, edit: impl FnOnce(&mut Session)) -> Scene {
    let scene = Scene::new(TestMode::IdleOnly, knobs, Vec::new()).await;
    let mut session = scene.session(knobs, patterns).await;
    session.speed.reference = None;
    session.load_trial = Some(waiting_ppt_trial());
    edit(&mut session);
    scene.save(&session);
    scene
}

/// The computer starts again: `clean`, or after a crash.
async fn reboot(mut scene: Scene, clean: bool, boot: &str) -> Scene {
    if clean {
        scene.hwd.hwd.lock().await.shutdown();
    }
    let opts = RealHwdOptions::default();
    scene.hwd = restart_real_hwd(scene.hwd, scene.env.dir.path(), opts).await;
    scene.bench.set_cpu(scene.hwd.cpu.clone());
    scene.bench.set_boot(boot);
    scene
}

async fn hours(scene: &Scene, count: u32) {
    let h = scene.spawn();
    pass_time(&h, count * HOUR).await;
    h.close().await;
}

// The trial comes to a verdict.

#[tokio::test]
async fn one_short_absence_an_hour_brings_a_limit_trial_to_its_verdict() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(scene.lkg(REAL_PPT).await, 900);
    assert_eq!(finished.patterns(900), [1; 6]);
    // The speed at factory values was measured once as well.
    assert_eq!(finished.at(FACTORY).len(), 3);
    // Nobody was asked before the verdict.
    let asked = scene.env.consults();
    assert_eq!(asked[0].reasons, [ConsultReason::TrialPassed]);
}

#[tokio::test]
async fn a_clean_restart_keeps_the_finished_runs_and_the_judged_speed() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 3).await;
    let before = finished.patterns(900);
    assert!(before.contains(&1) && before.contains(&0), "{before:?}");
    let scene = reboot(scene, true, "boot-1").await;
    hours(&scene, 5).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(finished.patterns(900), [1; 6]);
    assert_eq!(finished.at(FACTORY).len(), 3);
}

#[tokio::test]
async fn a_restart_before_the_speed_was_judged_measures_it_again() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 1).await;
    assert_eq!(finished.at(FACTORY).len(), 3);
    let scene = reboot(scene, true, "boot-1").await;
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(finished.at(FACTORY).len(), 6);
    assert_eq!(finished.patterns(900), [1; 6]);
}

#[tokio::test]
async fn an_unclean_restart_begins_the_trial_again() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 3).await;
    let before = finished.patterns(900);
    assert!(before.contains(&1) && before.contains(&0), "{before:?}");
    let scene = reboot(scene, false, "boot-1").await;
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    let again: Vec<usize> = before.iter().map(|n| n + 1).collect();
    assert_eq!(finished.patterns(900), again);
}

/// The daemon was stopped in an orderly way and says nothing of the crash that
/// followed. The brain, which went down with the computer, can tell.
#[tokio::test]
async fn a_crash_after_the_daemon_was_stopped_begins_the_trial_again() {
    for (case, boot, ends_well, again) in [
        ("the computer crashes", "boot-1", false, true),
        ("only the brain is killed", "boot-0", false, false),
        ("both are stopped", "boot-1", true, false),
    ] {
        let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
        let finished = hourly(&mut scene, NINE_MINUTES);
        let before = half_done(&scene, &finished).await;
        let h = scene.spawn();
        pass_time(&h, Duration::from_secs(60)).await;
        scene.hwd.hwd.lock().await.shutdown();
        if ends_well {
            h.close().await;
        } else {
            h.task.abort();
            let _ = h.task.await;
        }
        assert_eq!(finished.patterns(900), before, "{case}");
        let scene = reboot(scene, false, boot).await;
        hours(&scene, 8).await;
        assert!(scene.passed(REAL_PPT, 900), "{case}");
        let runs: Vec<usize> = before.iter().map(|n| n + 1).collect();
        let runs = if again { runs } else { vec![1; 6] };
        assert_eq!(finished.patterns(900), runs, "{case}");
    }
}

#[tokio::test]
async fn a_core_value_kept_between_two_pauses_voids_the_finished_runs() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 3).await;
    let before = finished.patterns(900);
    assert!(before.contains(&1) && before.contains(&0), "{before:?}");
    {
        let mut core = scene.hwd.hwd.lock().await;
        core.apply_candidate(&[change(&co(7), -3)], Instant::now())
            .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    let again: Vec<usize> = before.iter().map(|n| n + 1).collect();
    assert_eq!(finished.patterns(900), again);
}

#[tokio::test]
async fn a_few_idle_minutes_at_a_time_are_enough_for_the_reference_too() {
    // Two minutes: a warm-up and one counted run fit in.
    let mut scene = waiting_with(&[REAL_PPT], ALL_CORE, |_| ()).await;
    let finished = hourly(&mut scene, (25, 27));
    hours(&scene, 12).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.at(900));
    // Two for the reference, each with a warm-up.
    assert_eq!(finished.at(FACTORY).len(), 4);
}

// What becomes of the finished runs.

/// Three hours into the trial of [`SIX`]: some patterns are finished, some are
/// not.
async fn half_done(scene: &Scene, finished: &Finished) -> Vec<usize> {
    hours(scene, 3).await;
    let done = finished.patterns(900);
    assert!(done.contains(&1) && done.contains(&0), "{done:?}");
    done
}

/// Each run that was finished is made once more.
fn once_more(before: &[usize]) -> Vec<usize> {
    before.iter().map(|n| n + 1).collect()
}

fn mce(at_unix_ms: u64) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms,
        line: "mce".into(),
        cpu: None,
    }
}

#[tokio::test]
async fn an_error_between_two_pauses_voids_the_finished_runs() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    let before = half_done(&scene, &finished).await;
    // Half an hour after the values went off the hardware.
    scene
        .bench
        .push_error(mce(scene.env.clock.now_unix_ms() + 1));
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(finished.patterns(900), once_more(&before));
}

#[tokio::test]
async fn an_error_from_under_the_trial_that_is_logged_later_still_fails_it() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    let before = half_done(&scene, &finished).await;
    let on = scene.waiting().unwrap().progress.on_hardware;
    let last = on.last().unwrap().clone();
    assert!(last.to_ms.unwrap() > last.from_ms, "{on:?}");
    // The log was not looked at since that attempt began.
    let mut session = scene.env.session();
    session.last_check_ms = last.from_ms;
    scene.save(&session);
    scene.bench.push_error(mce(last.from_ms + MINUTE));
    hours(&scene, 8).await;
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert!(outcomes.contains(&TrialOutcome::Mce), "{outcomes:?}");
    assert!(!scene.passed(REAL_PPT, 900));
    assert_eq!(finished.patterns(900), before);
    assert_eq!(scene.lkg(REAL_PPT).await, FACTORY);
    assert_eq!(scene.waiting(), None);
}

#[tokio::test]
async fn an_unreadable_log_before_the_next_attempt_voids_the_finished_runs() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    let before = half_done(&scene, &finished).await;
    let mut reads = 0;
    let user = scene.user.clone();
    scene.bench.on_log(Box::new(move |_| {
        // One of an attempt, not of a round of monitoring.
        let idle = matches!(*user.subscribe().borrow(), Activity::Idle { .. });
        reads += u32::from(idle);
        idle && reads == 1
    }));
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(finished.patterns(900), once_more(&before));
}

#[tokio::test]
async fn in_a_boot_that_cannot_be_told_nothing_is_kept_over_a_pause() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    half_done(&scene, &finished).await;
    scene.bench.forget_boot();
    hours(&scene, 8).await;
    assert!(!scene.passed(REAL_PPT, 900));
    let done = scene.waiting().unwrap().progress.done;
    assert!(done.runs.is_empty(), "{done:?}");
}

#[tokio::test]
async fn a_stop_and_a_start_keep_the_finished_runs() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    half_done(&scene, &finished).await;
    let h = scene.spawn();
    h.send(Command::Stop).await;
    wait_for(|| scene.env.session().user_stopped).await;
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    pass_time(&h, 8 * HOUR).await;
    h.close().await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(finished.patterns(900), [1; 6]);
}

#[tokio::test]
async fn with_every_run_finished_the_log_decides_whether_the_values_are_kept() {
    for unread in [false, true] {
        let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
        let finished = hourly(&mut scene, NINE_MINUTES);
        half_done(&scene, &finished).await;
        let mut session = scene.env.session();
        let done = &mut session.load_trial.as_mut().unwrap().progress.done;
        let left = SIX_KINDS.len() - done.runs.len();
        for (kind, cpu) in SIX_KINDS.into_iter().rev().take(left) {
            done.runs.push(FinishedRun {
                kind,
                cpu: Some(cpu),
                period_ms: None,
                duration_ms: MINUTE,
                iterations_per_s: 1.0,
            });
        }
        scene.save(&session);
        let (runs, applies) = (finished.at(900).len(), scene.applies());
        if unread {
            let mut failed = false;
            scene.bench.on_log(Box::new(move |cpu| {
                let on = cpu.value_of(REAL_PPT) == 900;
                on && !std::mem::replace(&mut failed, true)
            }));
        }
        hours(&scene, 2).await;
        if unread {
            assert!(!scene.passed(REAL_PPT, 900));
            hours(&scene, 8).await;
            assert!(scene.passed(REAL_PPT, 900));
            assert!(finished.at(900).len() > runs + SIX_KINDS.len());
        } else {
            assert!(scene.passed(REAL_PPT, 900));
            assert_eq!(finished.at(900).len(), runs);
            assert_eq!(scene.applies(), applies + 1);
        }
    }
}

#[tokio::test]
async fn another_accepted_loss_judges_the_finished_measurement_again() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    let before = half_done(&scene, &finished).await;
    let mut session = scene.env.session();
    let progress = &mut session.load_trial.as_mut().unwrap().progress;
    // It passed because a loss of 60 percent was accepted.
    progress.measured.as_mut().unwrap().accepted_pct = 60;
    let readings = progress.readings.as_mut().unwrap();
    readings.single_core = Some(readings.reference.single_core * 0.5);
    scene.save(&session);
    let runs = finished.at(900).len();
    hours(&scene, 2).await;
    assert_eq!(finished.at(900).len(), runs);
    assert_eq!(finished.patterns(900), before);
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert!(outcomes.contains(&TrialOutcome::TooSlow), "{outcomes:?}");
    assert_eq!(scene.lkg(REAL_PPT).await, FACTORY);
}

#[tokio::test]
async fn a_source_of_activity_that_flaps_does_not_keep_the_loop_busy() {
    let scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    scene.away();
    // The user is back at once, and away again just as soon.
    scene.bench.on_fault(Box::new(|_, run, _| {
        run.load.then_some(RunFault::ReturnedAfter(Duration::ZERO))
    }));
    let h = scene.spawn();
    pass_time(&h, HOUR / 6).await;
    h.close().await;
    // At most one try in ten seconds, and it goes on trying.
    assert!((4..=62).contains(&scene.applies()), "{}", scene.applies());
}

#[tokio::test]
async fn half_a_reference_does_not_outlive_its_boot() {
    for restart in [false, true] {
        let mut scene = waiting_with(&[REAL_PPT], ALL_CORE, |_| ()).await;
        let finished = hourly(&mut scene, (25, 27));
        hours(&scene, 1).await;
        assert_eq!(finished.at(FACTORY).len(), 2);
        if restart {
            scene = reboot(scene, true, "boot-1").await;
        }
        hours(&scene, 12).await;
        assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.at(900));
        let made = if restart { 6 } else { 4 };
        assert_eq!(finished.at(FACTORY).len(), made);
    }
}

#[tokio::test]
async fn a_speed_under_the_trial_is_not_compared_across_a_restart() {
    for restart in [false, true] {
        let mut scene = waiting_with(&[REAL_PPT], ALL_CORE, |_| ()).await;
        let finished = hourly(&mut scene, (25, 27));
        hours(&scene, 3).await;
        // The reference is whole; of the trial only all cores were measured.
        assert_eq!(finished.at(FACTORY).len(), 4);
        assert_eq!(finished.at(900).len(), 2);
        if restart {
            scene = reboot(scene, true, "boot-1").await;
        }
        hours(&scene, 12).await;
        assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.at(900));
        // All cores, one core, each with a warm-up, and the pattern.
        let made = if restart { (8, 7) } else { (4, 5) };
        let runs = (finished.at(FACTORY).len(), finished.at(900).len());
        assert_eq!(runs, made);
    }
}

#[tokio::test]
async fn a_pause_with_room_for_the_warm_up_only_loses_no_finished_measurement() {
    let mut scene = waiting_with(&[REAL_PPT], ALL_CORE, |_| ()).await;
    hourly(&mut scene, (25, 27));
    hours(&scene, 3).await;
    let readings = |scene: &Scene| scene.waiting().unwrap().progress.readings;
    let before = readings(&scene).unwrap();
    assert!(before.all_core.is_some() && before.single_core.is_none());
    let finished = hourly(&mut scene, (25, 26));
    hours(&scene, 1).await;
    assert_eq!(finished.at(900).len(), 1);
    assert_eq!(readings(&scene), Some(before));
}

#[tokio::test]
async fn an_error_of_a_new_boot_is_not_blamed_on_a_trial_that_was_on_in_the_last_one() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 3).await;
    // The computer was shut down while the values were on.
    let candidate = "shut-down";
    {
        let mut core = scene.hwd.hwd.lock().await;
        core.apply_candidate(&[change(REAL_PPT, 900)], Instant::now())
            .unwrap();
    }
    let mut session = scene.env.session();
    let mut trial = session.load_trial.take().unwrap();
    trial.applied_ms = Some(scene.env.clock.now_unix_ms());
    trial.applied_boot = Some("boot-0".into());
    trial.candidate_id = Some(candidate.into());
    session.trial = Some(trial);
    scene.save(&session);
    let scene = reboot(scene, true, "boot-1").await;
    scene.env.clock.advance(Duration::from_secs(120));
    let at = scene.env.clock.now_unix_ms();
    scene.bench.push_error(mce(at - MINUTE));
    hours(&scene, 1).await;
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert!(!outcomes.contains(&TrialOutcome::Mce), "{outcomes:?}");
    assert!(scene.waiting().is_some());
}

#[tokio::test]
async fn a_daemon_that_lost_its_event_log_voids_the_finished_runs() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    let before = half_done(&scene, &finished).await;
    // The daemon counts from the beginning again.
    let mut session = scene.env.session();
    session.last_event_seq = session.last_event_seq.map(|seq| seq + 1000);
    scene.save(&session);
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(finished.patterns(900), once_more(&before));
}

/// Without the consent the daemon only monitors, and logs no such restart. One
/// of the previous version does not tell of it otherwise either.
#[tokio::test]
async fn an_unclean_restart_that_no_event_tells_of_voids_the_finished_runs() {
    for previous in [false, true] {
        let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
        if previous {
            scene.client.pretend_previous_version();
        }
        let finished = hourly(&mut scene, NINE_MINUTES);
        let before = half_done(&scene, &finished).await;
        withdraw_consent(&scene);
        let scene = reboot(scene, false, "boot-1").await;
        let told = scene.hwd.hwd.lock().await.events_since(0);
        let unclean = |e: &Event| matches!(e.kind, EventKind::UncleanBootAtLkg { .. });
        assert!(!told.iter().any(unclean), "{told:?}");
        hours(&scene, 1).await;
        give_consent(&scene).await;
        hours(&scene, 8).await;
        assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
        assert_eq!(finished.patterns(900), once_more(&before), "{previous}");
    }
}

#[tokio::test]
async fn a_measurement_that_is_no_verdict_is_made_again_and_not_judged_again() {
    let mut scene = waiting_with(&[REAL_PPT], ALL_CORE, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    // Warm-up and cut run of the first pause, warm-up and counted run of the
    // second.
    let mut wrong = 4;
    scene.bench.on_window(Box::new(move |cpu, window| {
        // Twice as fast as at factory.
        if cpu.value_of(REAL_PPT) == 900 && wrong > 0 {
            wrong -= 1;
            window.iterations_per_s *= 2.0;
        }
    }));
    hours(&scene, 8).await;
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert!(!outcomes.contains(&TrialOutcome::Untested), "{outcomes:?}");
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.at(900));
    // It was unclear once: the speed at factory was measured again too.
    assert_eq!(finished.at(FACTORY).len(), 6);
}

// Pauses that are too short.

#[tokio::test]
async fn pauses_too_short_for_the_test_of_the_plan_are_told_once() {
    let long = r#"{"kind":"cpu_all_core_heavy","minutes":10}"#;
    let mut scene = waiting_with(&[REAL_PPT], long, |_| ()).await;
    hourly(&mut scene, NINE_MINUTES);
    let h = scene.spawn();
    pass_time(&h, 7 * HOUR).await;
    let asked = scene.env.consults();
    assert_eq!(asked.len(), 1, "{:?}", asked.len());
    assert_eq!(asked[0].reasons, [ConsultReason::Interrupted]);
    let told = WaitingTrialReturns {
        in_a_row: 3,
        longest_minutes: 4,
        needed_minutes: 10,
    };
    assert_eq!(asked[0].waiting_trial_returns, Some(told));
    let session = scene.env.session();
    let waits = session.load_trial.or(session.trial);
    assert_eq!(waits.unwrap().changes, [change(REAL_PPT, 900)]);
    assert_eq!(session.idle_consults, 1);
    pass_time(&h, 41 * HOUR).await;
    h.close().await;
    // The same pauses are no news, however many there are.
    assert_eq!(scene.env.consults().len(), 1);
    assert!(
        !scene
            .outcomes(REAL_PPT, 900)
            .contains(&TrialOutcome::Passed)
    );
}

#[tokio::test]
async fn a_finished_run_begins_the_count_of_returns_anew() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |s| {
        let returns = &mut s.load_trial.as_mut().unwrap().returns;
        returns.in_a_row = 2;
        returns.longest_ms = MINUTE;
    })
    .await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 1).await;
    assert!(!finished.at(FACTORY).is_empty());
    assert_eq!(scene.waiting().unwrap().returns, Returns::default());
    assert!(scene.env.consults().is_empty());
}

// The re-test of the kept values.

/// Eight tuned cores are due for the re-test, each load for six minutes, which
/// is longer than an absence leaves the computer idle.
async fn due_retest() -> Scene {
    due_retest_of(REAL_CO_CORES).await
}

/// A re-test of the first `cores` cores is due.
async fn due_retest_of(cores: u8) -> Scene {
    let mut scene = Scene::new(TestMode::IdleOnly, &[REAL_TDC], Vec::new()).await;
    let cores: Vec<String> = (0..cores).map(co).collect();
    let kept: Vec<(&str, i32)> = cores.iter().map(|c| (c.as_str(), -5)).collect();
    keep_real_step(&scene.hwd, &kept).await;
    let mut session = scene.session(&[REAL_TDC], ALL_CORE).await;
    session.phase_index = 1;
    session.done_knobs = vec![id(REAL_TDC)];
    session.co_recheck = true;
    scene.save(&session);
    scene.retest = Some(RETEST);
    scene
}

const RETEST: Duration = Duration::from_secs(6 * 60);

/// How long each core on its own, and at last all of them, were loaded.
fn loaded(runs: &[BenchRun]) -> Vec<Duration> {
    let runs = without_gain(runs);
    let cpus = (0..u32::from(REAL_CO_CORES)).map(Some).chain([None]);
    let of = |cpu| runs.iter().filter(move |r| r.cpu == cpu);
    cpus.map(|cpu| of(cpu).map(|r| r.duration).sum()).collect()
}

#[tokio::test]
async fn the_retest_of_eight_cores_is_finished_over_short_absences() {
    for restart in [false, true] {
        let mut scene = due_retest().await;
        let finished = hourly(&mut scene, NINE_MINUTES);
        hours(&scene, 5).await;
        assert!(scene.env.session().co_recheck);
        assert!(!finished.at(FACTORY).is_empty());
        if restart {
            scene = reboot(scene, true, "boot-1").await;
        }
        hours(&scene, 15).await;
        assert!(!scene.env.session().co_recheck, "{restart}");
        // Each load for its six minutes, and no more.
        assert_eq!(loaded(&finished.at(FACTORY)), [RETEST; 9], "{restart}");
        assert_eq!(scene.lkg(&co(3)).await, -5);
    }
}

#[tokio::test]
async fn an_error_between_two_pauses_begins_the_retest_again() {
    let mut scene = due_retest().await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 5).await;
    let before = loaded(&finished.at(FACTORY));
    assert_eq!(before[0], RETEST);
    let at = scene.env.clock.now_unix_ms() + 1;
    scene.bench.push_error(mce(at));
    hours(&scene, 20).await;
    assert!(!scene.env.session().co_recheck);
    let after = loaded(&finished.at(FACTORY));
    let again: Vec<Duration> = before.iter().map(|ran| *ran + RETEST).collect();
    assert_eq!(after, again);
}

/// A new version of the program came with other loads: what the test finished
/// with those before says nothing of these.
#[tokio::test]
async fn other_loads_begin_the_retest_again() {
    let mut scene = due_retest().await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 5).await;
    let before = loaded(&finished.at(FACTORY));
    assert_eq!(before[0], RETEST);
    let mut session = scene.env.session();
    session.workload_version = 1;
    scene.save(&session);
    hours(&scene, 20).await;
    assert!(!scene.env.session().co_recheck);
    let after = loaded(&finished.at(FACTORY));
    let again: Vec<Duration> = before.iter().map(|ran| *ran + RETEST).collect();
    assert_eq!(after, again);
}

#[tokio::test]
async fn a_limit_trial_that_fails_begins_the_retest_again() {
    let mut scene = due_retest().await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 5).await;
    let mut session = scene.env.session();
    assert!(!session.co_recheck_runs.runs.is_empty());
    session.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        ALL_CORE,
    ));
    let mut trial = waiting_ppt_trial();
    trial.base.clear();
    session.load_trial = Some(trial);
    scene.save(&session);
    scene.bench.on_fault(Box::new(|_, run, cpu| {
        let on = run.load && cpu.value_of(REAL_PPT) == 900;
        on.then(|| RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        })
    }));
    scene.time = None;
    scene.away();
    let h = scene.spawn();
    wait_for(|| {
        scene
            .outcomes(REAL_PPT, 900)
            .contains(&TrialOutcome::ComputeMismatch)
    })
    .await;
    let runs = scene.env.session().co_recheck_runs.runs;
    h.close().await;
    assert!(runs.is_empty(), "{runs:?} {:?}", finished.at(900));
}

#[tokio::test]
async fn a_raise_finishes_the_retest_it_makes_over_short_absences() {
    let mut scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    let core = co(0);
    keep_real_step(&scene.hwd, &[(&core, -5), (REAL_PPT, 800)]).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    let mut trial = waiting_ppt_trial();
    trial.base.insert(id(REAL_PPT), 800);
    session.load_trial = Some(trial);
    scene.save(&session);
    scene.retest = Some(RETEST);
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 12).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.at(900));
    let mut runs = finished.at(900);
    runs.retain(|r| r.phase_id == "co_recheck");
    let mut wanted = [Duration::ZERO; 9];
    (wanted[0], wanted[8]) = (RETEST, RETEST);
    assert_eq!(loaded(&runs), wanted);
    // Nothing is left to test again.
    assert!(!scene.env.session().co_recheck);
    // The model sees each load of the re-test once, whatever its pieces, and
    // they leave room for the test of the plan.
    let asked = scene.env.consults();
    assert_eq!(asked[0].reasons, [ConsultReason::TrialPassed]);
    let loads = asked[0].windows.iter().filter_map(|w| match w {
        WindowBrief::Load(window) => Some(window),
        WindowBrief::Observation(_) => None,
    });
    let (retest, plan): (Vec<_>, Vec<_>) = loads.partition(|w| w.phase_id == "co_recheck");
    let minutes: Vec<u32> = retest.iter().map(|w| w.minutes).collect();
    assert_eq!(minutes, [6, 6]);
    assert!(!plan.is_empty());
}

// What the review of the first version found.

/// Takes the risk consent away, as an update with a new risk text does.
fn withdraw_consent(scene: &Scene) {
    std::fs::remove_file(scene.env.dir.path().join("state/consent.json")).unwrap();
}

async fn give_consent(scene: &Scene) {
    let mut core = scene.hwd.hwd.lock().await;
    core.accept_risk(RISK_TEXT_VERSION, Instant::now()).unwrap();
}

#[tokio::test]
async fn a_consent_given_before_the_brain_looks_hides_no_unclean_restart() {
    // Also when the computer was started again since, this time cleanly.
    for restarts in [&["boot-1"][..], &["boot-1", "boot-2"]] {
        let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
        let finished = hourly(&mut scene, NINE_MINUTES);
        let before = half_done(&scene, &finished).await;
        withdraw_consent(&scene);
        for (at, boot) in restarts.iter().enumerate() {
            scene = reboot(scene, at > 0, boot).await;
        }
        give_consent(&scene).await;
        hours(&scene, 8).await;
        assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
        assert_eq!(finished.patterns(900), once_more(&before), "{restarts:?}");
    }
}

#[tokio::test]
async fn a_clean_restart_without_the_consent_keeps_the_finished_runs() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    half_done(&scene, &finished).await;
    withdraw_consent(&scene);
    let scene = reboot(scene, true, "boot-1").await;
    hours(&scene, 1).await;
    give_consent(&scene).await;
    hours(&scene, 8).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.patterns(900));
    assert_eq!(finished.patterns(900), [1; 6]);
}
#[tokio::test]
async fn single_failures_hours_apart_do_not_end_the_retest() {
    let mut scene = due_retest().await;
    let mut failed = std::collections::BTreeSet::new();
    let finished = hourly_with(&mut scene, NINE_MINUTES, move |hour, run, _| {
        let fails = [1, 4, 7].contains(&hour) && run.phase_id == "co_recheck";
        (fails && failed.insert(hour)).then(|| RunFault::Error("no load".into()))
    });
    hours(&scene, 30).await;
    assert!(!scene.env.session().co_recheck);
    assert_eq!(loaded(&finished.at(FACTORY)), [RETEST; 9]);
}

/// The same for the reference and the trial: what was finished before a
/// failure stays, and no number of them ends the trial or lets it pass early.
#[tokio::test]
async fn single_failures_hours_apart_do_not_end_a_limit_trial() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let failed = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
    let seen = failed.clone();
    let finished = hourly_with(&mut scene, NINE_MINUTES, move |hour, _, at| {
        let fails = [0, 2, 3, 4, 5].contains(&hour);
        let new = fails && seen.lock().unwrap().insert(hour, at).is_none();
        new.then(|| RunFault::Error("no load".into()))
    });
    hours(&scene, 24).await;
    let failed = failed.lock().unwrap();
    assert_eq!(failed[&0], FACTORY);
    assert_eq!(failed.values().filter(|at| **at == 900).count(), 4);
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.at(900));
    assert_eq!(finished.patterns(900), [1; 6]);
}

/// The loads do not work: the test is not done, the computer is not kept busy
/// with it, and the model hears of it once. Nor does a load that works end the
/// count in a boot that cannot be told, where it is made again every time.
#[tokio::test]
async fn a_retest_whose_loads_never_work_stays_due_and_is_told_once() {
    for known in [true, false] {
        let mut scene = due_retest().await;
        if !known {
            scene.bench.forget_boot();
        }
        let failed = Arc::new(Mutex::new(0));
        let count = failed.clone();
        hourly_with(&mut scene, NINE_MINUTES, move |_, run, _| {
            let fails = run.phase_id == "co_recheck" && (known || run.cpu != Some(0));
            fails.then(|| {
                *count.lock().unwrap() += 1;
                RunFault::Error("no load".into())
            })
        });
        scene.retest = Some(Duration::from_secs(60));
        hours(&scene, 72).await;
        let session = scene.env.session();
        assert!(session.co_recheck && !session.co_recheck_running);
        let failed = *failed.lock().unwrap();
        // Three sweeps a day, and the days are not given up.
        assert!((6..=12).contains(&failed), "{known}: {failed}");
        let asked = scene.env.consults();
        let told = asked
            .iter()
            .filter(|c| c.reasons.contains(&ConsultReason::ErrorEvent));
        assert_eq!(told.count(), 1, "{known}");
    }
}

fn trip_event() -> EventKind {
    EventKind::ThermalTrip {
        metric: "cpu.temp_c".parse().unwrap(),
        value_c: 99.0,
        limit_c: 95.0,
        cooling: std::collections::BTreeMap::new(),
    }
}

/// The computer overheats in the second load of every sweep.
#[tokio::test]
async fn a_retest_that_overheats_every_time_is_neither_done_nor_repeated_at_once() {
    let mut scene = due_retest().await;
    let client = scene.client.clone();
    let runs = Arc::new(Mutex::new(0));
    let count = runs.clone();
    hourly_with(&mut scene, NINE_MINUTES, move |_, run, _| {
        if run.phase_id == "co_recheck" {
            let mut runs = count.lock().unwrap();
            *runs += 1;
            if *runs % 2 == 0 {
                client.inject_event(trip_event());
            }
        }
        None
    });
    hours(&scene, 72).await;
    assert!(scene.env.session().co_recheck);
    let runs = *runs.lock().unwrap();
    assert!((4..=16).contains(&runs), "{runs}");
    let asked = scene.env.consults();
    let told = asked
        .iter()
        .filter(|c| c.reasons.contains(&ConsultReason::Thermal))
        .count();
    // News once, however often it comes back.
    assert_eq!(told, 1);
}

/// What goes wrong in a load of the re-test, with no kept value to blame.
#[derive(Debug, Clone, Copy)]
enum Trouble {
    MachineCheck,
    Gpu,
    Trip,
    TripAndMachineCheck,
    /// A wrong result on [`UNTUNED`].
    Mismatch,
    /// The load crashes there.
    LoadCrash,
}

/// A CPU whose core is at factory where fewer than all are tuned.
const UNTUNED: u32 = 5;

/// Makes `trouble` of the load with that number, and returns their count.
fn troubled(
    scene: &mut Scene,
    trouble: impl Fn(u32) -> Option<Trouble> + Send + 'static,
) -> Arc<Mutex<u32>> {
    let client = scene.client.clone();
    let clock = scene.env.clock.clone();
    let count = Arc::new(Mutex::new(0));
    let hits = count.clone();
    hourly_with(scene, NINE_MINUTES, move |_, run, _| {
        if run.phase_id != "co_recheck" {
            return None;
        }
        let mut hits = hits.lock().unwrap();
        let trouble = trouble(*hits)?;
        // Of a core on its own it is known whose result it was.
        if matches!(trouble, Trouble::Mismatch | Trouble::LoadCrash) && run.cpu.is_some() {
            return None;
        }
        *hits += 1;
        let mut error = mce(clock.now_unix_ms());
        match trouble {
            Trouble::Trip => {
                client.inject_event(trip_event());
                return None;
            }
            Trouble::TripAndMachineCheck => client.inject_event(trip_event()),
            Trouble::Mismatch => {
                let cpus = vec![UNTUNED];
                return Some(RunFault::Mismatch { count: 1, cpus });
            }
            Trouble::LoadCrash => return Some(RunFault::LoadCrash(Some(UNTUNED), Vec::new())),
            Trouble::Gpu => error.kind = KernelErrorKind::NvidiaXid { xid: Some(79) },
            Trouble::MachineCheck => {}
        }
        Some(RunFault::Kernel(error))
    });
    count
}

fn times_told(scene: &Scene, reason: ConsultReason) -> usize {
    let asked = scene.env.consults();
    asked.iter().filter(|c| c.reasons.contains(&reason)).count()
}

/// The same trouble in each re-test is news once: after that the model is
/// asked no more often than if it had not come back, and the re-tests come
/// further and further apart.
#[tokio::test]
async fn the_same_trouble_in_each_retest_is_told_once() {
    for (trouble, reason) in [
        (Trouble::MachineCheck, ConsultReason::ErrorEvent),
        (Trouble::Trip, ConsultReason::Thermal),
        (Trouble::TripAndMachineCheck, ConsultReason::Thermal),
        (Trouble::Mismatch, ConsultReason::ErrorEvent),
        (Trouble::LoadCrash, ConsultReason::ErrorEvent),
    ] {
        // What shows on the core of a kept value is no trouble that stays.
        let cores = match trouble {
            Trouble::Mismatch | Trouble::LoadCrash => 2,
            _ => REAL_CO_CORES,
        };
        let mut once = due_retest_of(cores).await;
        troubled(&mut once, move |hit| (hit == 0).then_some(trouble));
        hours(&once, 240).await;
        assert!(!once.env.session().co_recheck);
        assert_eq!(times_told(&once, reason), 1);

        let mut each = due_retest_of(cores).await;
        let hits = troubled(&mut each, move |_| Some(trouble));
        hours(&each, 240).await;
        assert!(each.env.session().co_recheck);
        assert_eq!(times_told(&each, reason), 1, "{trouble:?}");
        // What came back is on record for the next question all the same.
        let shown = each.env.consults();
        let shown = shown.iter().filter(|c| {
            let trip = |e: &EventBrief| matches!(e, EventBrief::ThermalTrip { .. });
            let mut windows = c.windows.iter();
            c.events.iter().any(trip)
                || windows.any(|w| {
                    matches!(w, WindowBrief::Load(w)
                        if w.mismatches > 0 || w.load_crashed || !w.kernel_errors.is_empty())
                })
        });
        assert!(shown.count() >= 2, "{trouble:?}");
        let (once, each) = (once.env.consults().len(), each.env.consults().len());
        assert!(each <= once + 1, "{trouble:?}: {each} questions, {once}");
        let hits = *hits.lock().unwrap();
        assert!((3..=5).contains(&hits), "{trouble:?}: {hits} re-tests");
    }
}

#[tokio::test]
async fn another_trouble_in_the_retest_is_news() {
    let mut scene = due_retest().await;
    let hits = troubled(&mut scene, |hit| {
        Some(match hit % 2 {
            0 => Trouble::MachineCheck,
            _ => Trouble::Gpu,
        })
    });
    hours(&scene, 240).await;
    // Each of them once, also when they take turns.
    assert_eq!(times_told(&scene, ConsultReason::ErrorEvent), 2);
    let hits = *hits.lock().unwrap();
    assert!((3..=6).contains(&hits), "{hits}");
}

#[tokio::test]
async fn the_same_trouble_with_other_kept_values_is_news() {
    let mut scene = due_retest().await;
    troubled(&mut scene, |_| Some(Trouble::MachineCheck));
    hours(&scene, 60).await;
    assert_eq!(times_told(&scene, ConsultReason::ErrorEvent), 1);
    keep_real_step(&scene.hwd, &[(co(7).as_str(), -3)]).await;
    hours(&scene, 120).await;
    assert_eq!(times_told(&scene, ConsultReason::ErrorEvent), 2);
}

/// Cores 0 and 1 are tuned, and each load of all cores in the re-test has the
/// fault that `fault` makes of its number.
async fn faults_beside_the_tuned(
    fault: impl Fn(usize, u64) -> RunFault + Send + 'static,
) -> (Scene, Arc<Mutex<usize>>) {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| s.co_recheck = true).await;
    let clock = scene.env.clock.clone();
    let count = Arc::new(Mutex::new(0));
    let hits = count.clone();
    scene.bench.on_fault(Box::new(move |_, run, _| {
        (run.phase_id == "co_recheck" && run.cpu.is_none()).then(|| {
            let mut hits = hits.lock().unwrap();
            *hits += 1;
            fault(*hits - 1, clock.now_unix_ms())
        })
    }));
    (scene, count)
}

/// An error on another core is another error, for a model that asks for no
/// next consultation too. The second logical CPU of a core is no other core.
#[tokio::test]
async fn the_same_trouble_on_another_core_is_news() {
    let checked = |cpu, at| RunFault::Kernel(KernelError { cpu, ..mce(at) });
    let wrong = |cpu: Option<u32>, _| RunFault::Mismatch {
        count: 1,
        cpus: cpu.into_iter().collect(),
    };
    type Fault = fn(Option<u32>, u64) -> RunFault;
    let crash = |cpu: Option<u32>, _| RunFault::LoadCrash(cpu, Vec::new());
    let faults: [(&str, Fault, bool); 3] = [
        ("machine check", checked, true),
        ("wrong result", wrong, false),
        ("crashed load", crash, false),
    ];
    for (name, fault, held_on_none) in faults {
        for (cpus, told) in [
            ([Some(5); 6], 1),
            ([Some(5), Some(13), Some(5), Some(13), Some(5), Some(5)], 1),
            ([Some(5), Some(6), Some(5), Some(7), Some(6), Some(7)], 3),
            ([None, Some(5), None, Some(5), None, Some(5)], 2),
        ] {
            // What the load shows on no known core steps the kept values back
            // and ends the re-test.
            if cpus.contains(&None) && !held_on_none {
                continue;
            }
            let (scene, hits) =
                faults_beside_the_tuned(move |hit, at| fault(cpus[hit % 6], at)).await;
            hours(&scene, 14 * 24).await;
            let case = format!("{name} on {cpus:?}");
            assert_eq!(
                times_told(&scene, ConsultReason::ErrorEvent),
                told,
                "{case}"
            );
            let hits = *hits.lock().unwrap();
            assert!((4..=20).contains(&hits), "{case}: {hits}");
        }
    }
}

/// The load fails and names no core: every kept value takes one step back, the
/// re-test is over and the model hears of it once.
#[tokio::test]
async fn trouble_on_no_known_core_steps_each_kept_one_back_and_ends_the_retest() {
    for fault in [
        RunFault::LoadCrash(None, Vec::new()),
        RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        },
    ] {
        let case = format!("{fault:?}");
        let (scene, hits) = faults_beside_the_tuned(move |_, _| fault.clone()).await;
        hours(&scene, 14 * 24).await;
        assert_eq!(*hits.lock().unwrap(), 1, "{case}");
        assert_eq!(scene.lkg(&co(0)).await, -4, "{case}");
        assert_eq!(scene.lkg(&co(1)).await, -4, "{case}");
        assert!(!scene.env.session().co_recheck, "{case}");
        assert_eq!(times_told(&scene, ConsultReason::ErrorEvent), 1, "{case}");
    }
}

/// An error that is logged between two loads, or after the last, is shown
/// with the load before it or the one that found it, also as it comes back.
#[tokio::test]
async fn an_error_between_two_loads_of_the_retest_is_on_record() {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| s.co_recheck = true).await;
    let loaded = Arc::new(Mutex::new(false));
    let (began, bench) = (loaded.clone(), scene.bench.clone());
    scene.bench.on_fault(Box::new(move |_, run, _| {
        *began.lock().unwrap() |= run.phase_id == "co_recheck" && run.cpu.is_none();
        None
    }));
    // The daemon is asked between two loads and after the last.
    let clock = scene.env.clock.clone();
    let logged = Arc::new(Mutex::new(0));
    let count = logged.clone();
    let log = move || {
        if std::mem::take(&mut *loaded.lock().unwrap()) {
            *count.lock().unwrap() += 1;
            bench.push_error(mce(clock.now_unix_ms()));
        }
    };
    scene.client.on_call("knobs", Box::new(log));
    hours(&scene, 10 * 24).await;
    assert_eq!(times_told(&scene, ConsultReason::ErrorEvent), 1);
    let logged = *logged.lock().unwrap();
    assert!(logged >= 3, "{logged}");
    let windows = scene.env.store().windows_since(0, 10_000).unwrap();
    let shown = windows.iter().filter(|w| !w.kernel_errors.is_empty());
    assert_eq!(shown.count(), logged);
}

/// So is one that was logged before the load that has an error of its own.
#[tokio::test]
async fn an_error_before_a_load_with_another_is_on_record() {
    let (scene, hits) = faults_beside_the_tuned(|_, at| RunFault::Kernel(mce(at))).await;
    let (bench, clock) = (scene.bench.clone(), scene.env.clock.clone());
    let left = Arc::new(Mutex::new(scene.bench.runs().len()));
    let log = move || {
        // After the first load of the re-test.
        let runs = bench.runs();
        let mut left = left.lock().unwrap();
        if runs.len() > *left && runs.last().is_some_and(|run| run.cpu == Some(0)) {
            *left = runs.len();
            bench.push_error(KernelError {
                cpu: Some(6),
                ..mce(clock.now_unix_ms())
            });
        }
    };
    scene.client.on_call("knobs", Box::new(log));
    hours(&scene, 12).await;
    assert_eq!(*hits.lock().unwrap(), 1);
    let windows = scene.env.store().windows_since(0, 10_000).unwrap();
    let shown: Vec<_> = windows.iter().flat_map(|w| &w.kernel_errors).collect();
    let mut cpus: Vec<_> = shown.iter().map(|error| error.cpu).collect();
    cpus.sort_unstable();
    assert_eq!(cpus, [None, Some(6)]);
}

/// A load that could not be run, was told, and worked is news when it fails
/// again.
#[tokio::test]
async fn a_load_that_worked_since_it_was_told_is_told_again() {
    let mut scene = due_retest().await;
    let bad = Arc::new(Mutex::new(vec![3, 4]));
    let cpus = bad.clone();
    hourly_with(&mut scene, NINE_MINUTES, move |_, run, _| {
        let hit = run.phase_id == "co_recheck"
            && run
                .cpu
                .is_some_and(|cpu| cpus.lock().unwrap().contains(&cpu));
        hit.then(|| RunFault::Error("no load".into()))
    });
    let told = |scene: &Scene| times_told(scene, ConsultReason::ErrorEvent);
    hours(&scene, 48).await;
    assert_eq!(told(&scene), 1);
    // The other one goes on failing, which the model knows.
    *bad.lock().unwrap() = vec![4];
    hours(&scene, 48).await;
    assert_eq!(told(&scene), 1);
    // An error has every load made again.
    *bad.lock().unwrap() = vec![3, 4];
    let at = scene.env.clock.now_unix_ms() + 1;
    scene.bench.push_error(mce(at));
    hours(&scene, 96).await;
    assert_eq!(told(&scene), 2);
    assert!(scene.env.session().co_recheck);
}

/// Loads that never work leave the others to be made, however often the brain
/// starts anew, and are all that stays due.
#[tokio::test]
async fn loads_that_never_work_do_not_keep_the_others_from_being_made() {
    for broken in [vec![3], vec![2, 3, 4]] {
        let mut scene = due_retest().await;
        let works = Arc::new(Mutex::new(false));
        let failed = Arc::new(Mutex::new(0));
        let (count, mended, bad) = (failed.clone(), works.clone(), broken.clone());
        let finished = hourly_with(&mut scene, NINE_MINUTES, move |_, run, _| {
            let hit = run.phase_id == "co_recheck" && run.cpu.is_some_and(|c| bad.contains(&c));
            (hit && !*mended.lock().unwrap()).then(|| {
                *count.lock().unwrap() += 1;
                RunFault::Error("no load".into())
            })
        });
        for _ in 0..4 {
            hours(&scene, 24).await;
        }
        let mut wanted = [RETEST; 9];
        for &core in &broken {
            wanted[core as usize] = Duration::ZERO;
        }
        assert_eq!(loaded(&finished.at(FACTORY)), wanted, "{broken:?}");
        assert!(scene.env.session().co_recheck);
        assert_eq!(times_told(&scene, ConsultReason::ErrorEvent), 1);
        let failed = *failed.lock().unwrap();
        assert!((4..=20).contains(&failed), "{broken:?}: {failed}");
        // It is all that is left to be made once it works.
        *works.lock().unwrap() = true;
        hours(&scene, 48).await;
        assert!(!scene.env.session().co_recheck);
        assert_eq!(loaded(&finished.at(FACTORY)), [RETEST; 9], "{broken:?}");
    }
}

#[tokio::test]
async fn a_trip_that_waits_to_be_told_does_not_leave_the_retest_done() {
    let mut scene = due_retest().await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 5).await;
    assert_eq!(loaded(&finished.at(FACTORY))[0], RETEST);
    // The model cannot be asked, and an earlier trip waits to be told.
    let refused = (0..500).map(|_| Err(aituner_ai::AiError::Auth)).collect();
    scene.env.provider = Arc::new(crate::trial::consulting(refused));
    let mut session = scene.env.session();
    session.pending_reasons = vec![ConsultReason::Thermal];
    scene.save(&session);
    let client = scene.client.clone();
    let mut once = Some(());
    let seen = Finished::default();
    let all = seen.clone();
    scene.time = None;
    scene.away();
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        if run.load {
            if once.take().is_some() {
                client.inject_event(trip_event());
            }
            let at = cpu.value_of(REAL_PPT);
            all.0.lock().unwrap().push((at, run.clone()));
        }
        None
    }));
    let h = scene.spawn();
    pass_time(&h, 5 * HOUR).await;
    assert!(scene.env.session().co_recheck);
    // The sweep did not go on with what the trip had left in doubt.
    assert_eq!(seen.at(FACTORY).len(), 1);
    // It is made again, whole, once the computer had time to cool down.
    pass_time(&h, 25 * HOUR).await;
    h.close().await;
    assert!(!scene.env.session().co_recheck);
    let mut again = loaded(&seen.at(FACTORY));
    again[seen.at(FACTORY)[0].cpu.unwrap() as usize] -= seen.at(FACTORY)[0].duration;
    assert_eq!(again, [RETEST; 9]);
}

#[tokio::test]
async fn a_night_asleep_is_no_undisturbed_time() {
    let long = r#"{"kind":"cpu_all_core_heavy","minutes":10}"#;
    let mut scene = waiting_with(&[REAL_PPT], long, |_| ()).await;
    let mut slept = false;
    // The computer is suspended during one run and woken by the user.
    hourly_with(&mut scene, NINE_MINUTES, move |hour, run, at| {
        let now = hour == 2 && at == 900 && run.duration.as_secs() == 600;
        (now && !std::mem::replace(&mut slept, true)).then(|| RunFault::WokenByTheUser {
            ran: Duration::from_secs(60),
            slept: Duration::from_secs(8 * 3600),
        })
    });
    hours(&scene, 24).await;
    let asked = scene.env.consults();
    let told: Vec<_> = asked
        .iter()
        .filter_map(|c| c.waiting_trial_returns)
        .collect();
    let longest: Vec<u32> = told.iter().map(|r| r.longest_minutes).collect();
    assert!(longest.contains(&4), "{told:?}");
    assert_eq!(longest.iter().max(), Some(&4));
}

#[tokio::test]
async fn the_time_that_a_cut_reference_had_is_counted_from_its_own_start() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    hourly(&mut scene, (25, 26));
    hours(&scene, 4).await;
    let returns = scene.waiting().unwrap().returns;
    assert!(returns.own && returns.in_a_row >= 3, "{returns:?}");
    assert!((1..=MINUTE).contains(&returns.longest_ms), "{returns:?}");
}
#[tokio::test]
async fn shorter_tests_for_the_waiting_trial_bring_no_second_question() {
    let short = r#"{"kind":"cpu_all_core_heavy","minutes":3}"#;
    let plan = plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        short,
    );
    let plan = serde_json::to_string(&plan).unwrap();
    let answer = decision_json(&[], &[], "revise").replace(
        r#""explain""#,
        &format!(r#""plan_revision":{plan},"explain""#),
    );
    let mut scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], vec![answer]).await;
    let long = r#"{"kind":"cpu_all_core_heavy","minutes":10}"#;
    let mut session = scene.session(&[REAL_PPT], long).await;
    session.speed.reference = None;
    session.load_trial = Some(waiting_ppt_trial());
    scene.save(&session);
    let finished = hourly(&mut scene, NINE_MINUTES);
    hours(&scene, 12).await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", finished.at(900));
    let asked = scene.env.consults();
    let reasons: Vec<_> = asked.iter().map(|c| c.reasons.clone()).collect();
    assert_eq!(reasons[0], [ConsultReason::Interrupted]);
    assert_eq!(reasons[1], [ConsultReason::TrialPassed], "{reasons:?}");
}

/// A stop comes between the reservation and the apply, and with it an error.
#[tokio::test]
async fn an_error_is_not_blamed_on_a_trial_whose_values_were_never_sent() {
    let mut scene = waiting_with(&[REAL_PPT], SIX, |_| ()).await;
    let finished = hourly(&mut scene, NINE_MINUTES);
    half_done(&scene, &finished).await;
    // From here on nobody cuts a run.
    scene.time = None;
    scene.bench.on_fault(Box::new(|_, _, _| None));
    scene.away();
    let h = scene.spawn();
    let once = Mutex::new(Some(h.commands.clone()));
    let (bench, clock) = (scene.bench.clone(), scene.env.clock.clone());
    let applies = scene.applies();
    scene.client.on_call(
        "reserve_candidate",
        Box::new(move || {
            if let Some(commands) = once.lock().unwrap().take() {
                commands.try_send(Command::Stop).unwrap();
                // After the last look at the log, and before the next one.
                clock.advance(Duration::from_secs(1));
                bench.push_error(mce(clock.now_unix_ms()));
                clock.advance(Duration::from_secs(1));
            }
        }),
    );
    wait_for(|| scene.env.session().user_stopped).await;
    assert_eq!(scene.applies(), applies);
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    let ended = |o: &TrialOutcome| matches!(o, TrialOutcome::Passed | TrialOutcome::Mce);
    wait_for(|| scene.outcomes(REAL_PPT, 900).iter().any(ended)).await;
    h.close().await;
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert_eq!(outcomes.last(), Some(&TrialOutcome::Passed), "{outcomes:?}");
}

/// The brain knows no logical CPU of the last core, so its load cannot be
/// made: the re-test is not done, and the other loads are not made again.
#[tokio::test]
async fn a_retest_with_a_core_that_cannot_be_loaded_stays_due() {
    let mut scene = due_retest().await;
    scene.layout.pop();
    let finished = Finished::default();
    let all = finished.clone();
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        if run.load {
            let at = cpu.value_of(REAL_PPT);
            all.0.lock().unwrap().push((at, run.clone()));
        }
        None
    }));
    scene.away();
    let h = scene.spawn();
    pass_time(&h, 72 * HOUR).await;
    h.close().await;
    assert!(scene.env.session().co_recheck);
    let mut wanted = [RETEST; 9];
    wanted[7] = Duration::ZERO;
    assert_eq!(loaded(&finished.at(FACTORY)), wanted);
    let asked = scene.env.consults();
    let told = asked
        .iter()
        .filter(|c| c.reasons.contains(&ConsultReason::ErrorEvent));
    assert_eq!(told.count(), 1);
}

// A trial of a core, which is no limit trial.

/// A trial of core 1 waits, in a phase that runs `patterns`.
async fn core_trial(patterns: &str, answers: Vec<String>) -> Scene {
    let core = co(1);
    let scene = Scene::new(TestMode::IdleOnly, &[&core], answers).await;
    let mut session = scene.session(&[&core], patterns).await;
    let mut trial = waiting_ppt_trial();
    trial.limit_trial = false;
    trial.changes = vec![change(&core, -5)];
    trial.base = [(id(&core), 0)].into();
    session.trial = Some(trial);
    scene.save(&session);
    scene
}

/// A user as in [`hourly`], with time that also goes on where the brain waits
/// for nothing but them.
pub(crate) struct Waited {
    pub(crate) finished: Finished,
    time: Arc<Hourly>,
}

impl Waited {
    pub(crate) fn new(scene: &mut Scene, idle: (u64, u64)) -> Self {
        let time = Arc::new(Hourly {
            clock: scene.env.clock.clone(),
            user: scene.user.clone(),
            began: scene.env.clock.now_unix_ms(),
            idle,
        });
        let finished = hourly(scene, idle);
        Self { finished, time }
    }

    /// Plays until `done`, for `count` hours at most.
    pub(crate) async fn hours_until(&self, scene: &Scene, count: u32, done: impl Fn() -> bool) {
        let h = scene.spawn();
        let end = h.clock.now_unix_ms() + u64::from(count) * 60 * MINUTE;
        while h.clock.now_unix_ms() < end && !done() {
            let before = h.clock.now_unix_ms();
            if self.time.user.is_waited_for(&*h.clock).await {
                let step = self
                    .time
                    .left()
                    .map_or(self.time.until_change(), |_| MINUTE);
                let step = step.min(end - before);
                self.time.sleep(Duration::from_millis(step)).await;
            }
        }
        h.close().await;
    }

    pub(crate) async fn hours(&self, scene: &Scene, count: u32) {
        self.hours_until(scene, count, || false).await;
    }
}

#[tokio::test]
async fn a_core_trial_keeps_its_finished_runs_over_short_absences() {
    for restart in [false, true] {
        let mut scene = core_trial(SIX, Vec::new()).await;
        // Three of the six runs fit an absence, the first of them made longer
        // for the core under test.
        let waited = Waited::new(&mut scene, FIVE_MINUTES);
        waited.hours(&scene, 1).await;
        let before = waited.finished.patterns(FACTORY);
        assert!(before.contains(&1) && before.contains(&0), "{before:?}");
        if restart {
            scene = reboot(scene, true, "boot-1").await;
        }
        waited.hours(&scene, 6).await;
        assert!(scene.passed(&co(1), -5), "{:?}", scene.env.trials());
        assert_eq!(waited.finished.patterns(FACTORY), [1; 6], "{restart}");
        // Nobody was asked before the verdict.
        let asked = scene.env.consults();
        assert_eq!(asked[0].reasons, [ConsultReason::TrialPassed]);
    }
}

/// The computer is started again in the middle of a run.
#[tokio::test]
async fn a_clean_restart_under_a_core_trial_does_not_end_it() {
    let mut scene = core_trial(SIX, Vec::new()).await;
    let waited = Waited::new(&mut scene, FIVE_MINUTES);
    waited.hours(&scene, 1).await;
    let before = waited.finished.patterns(FACTORY);
    let value = change(&co(1), -5);
    {
        let mut core = scene.hwd.hwd.lock().await;
        core.apply_candidate(std::slice::from_ref(&value), Instant::now())
            .unwrap();
    }
    let mut session = scene.env.session();
    let trial = session.trial.as_mut().unwrap();
    trial.applied_ms = Some(scene.env.clock.now_unix_ms());
    trial.applied_boot = Some("boot-0".into());
    trial.candidate_id = Some("shut-down".into());
    scene.save(&session);
    let scene = reboot(scene, true, "boot-1").await;
    waited.hours(&scene, 6).await;
    assert!(scene.passed(&co(1), -5), "{:?}", scene.env.trials());
    assert!(before.contains(&1), "{before:?}");
    assert_eq!(waited.finished.patterns(FACTORY), [1; 6]);
}

/// The crash ends the trial, and the same values proposed again show anew what
/// they are worth.
#[tokio::test]
async fn an_unclean_restart_begins_a_core_trial_again() {
    let mut scene = core_trial(SIX, vec![propose(&[(&co(1), -5)])]).await;
    let waited = Waited::new(&mut scene, FIVE_MINUTES);
    waited.hours(&scene, 1).await;
    let before = waited.finished.patterns(FACTORY);
    assert!(before.contains(&1) && before.contains(&0), "{before:?}");
    let scene = reboot(scene, false, "boot-1").await;
    waited.hours(&scene, 8).await;
    assert!(scene.passed(&co(1), -5), "{:?}", scene.env.trials());
    assert_eq!(waited.finished.patterns(FACTORY), once_more(&before));
}

fn returns_told(context: &ConsultContext) -> serde_json::Value {
    serde_json::to_value(context).unwrap()["idle_trial_returns"].clone()
}

/// The model learns once how long the pauses were and how long the run is. The
/// trial stays, also while it is asked.
#[tokio::test]
async fn a_core_trial_that_fits_no_absence_is_told_once_and_stays() {
    let long = r#"{"kind":"cpu_single_core_heavy","core":1,"minutes":10}"#;
    let mut scene = core_trial(long, Vec::new()).await;
    let waited = Waited::new(&mut scene, NINE_MINUTES);
    waited.hours(&scene, 60).await;
    let asked = scene.env.consults();
    // At once only one time. The questions whose time came go on beside it at
    // their pace, which is four hours after the first few, and each names it.
    let told: Vec<_> = asked.iter().map(returns_told).collect();
    let at_once = |c: &&aituner_ai::ConsultContext| c.reasons != [ConsultReason::Scheduled];
    assert_eq!(asked.iter().filter(at_once).count(), 1, "{told:?}");
    assert!(asked.len() <= 60 / 4 + 6, "{}: {told:?}", asked.len());
    // The four minutes come out a little shorter or longer.
    let longest = told.iter().map(|t| t["longest_minutes"].as_u64().unwrap());
    let longest: Vec<u64> = longest.collect();
    assert!(longest.is_sorted(), "{told:?}");
    assert!(
        longest.iter().all(|minutes| (3..=5).contains(minutes)),
        "{told:?}"
    );
    let values = serde_json::json!([{"knob": co(1), "value": -5}]);
    assert_eq!(told[0]["values"], values, "{told:?}");
    assert_eq!(told[0]["in_a_row"], 3, "{told:?}");
    assert_eq!(told[0]["needed_minutes"], 10, "{told:?}");
    assert_eq!(asked[0].reasons, [ConsultReason::Interrupted]);
    let session = scene.env.session();
    assert_eq!(session.trial.unwrap().changes, [change(&co(1), -5)]);
    assert!(waited.finished.at(FACTORY).is_empty());
}

#[tokio::test]
async fn a_core_trial_goes_on_with_what_it_has_shown_after_the_answer() {
    let short = r#"{"kind":"cpu_single_core_light","core":1,"minutes":1}"#;
    let long = r#"{"kind":"cpu_single_core_heavy","core":1,"minutes":10}"#;
    let less = r#"{"kind":"cpu_single_core_heavy","core":1,"minutes":3}"#;
    let core = co(1);
    let mode = TestMode::IdleOnly;
    let plan = plan_with(
        Goal::HighestPerformance,
        mode,
        &[&core],
        &[short, less].join(","),
    );
    let revised = |acts: &[(&str, i32)]| {
        let plan = serde_json::to_string(&plan).unwrap();
        let with = format!(r#""plan_revision":{plan},"explain""#);
        decision_json(acts, &[], "shorter").replacen(r#""explain""#, &with, 1)
    };
    // It may name the values again or not.
    for answer in [revised(&[]), revised(&[(&core, -5)])] {
        let mut scene = core_trial(&[short, long].join(","), vec![answer.clone()]).await;
        // Long enough for every run that the program asks for.
        let waited = Waited::new(&mut scene, (25, 31));
        let passed = || scene.passed(&core, -5);
        waited.hours_until(&scene, 12, passed).await;
        assert!(passed(), "{answer}");
        let runs = waited.finished.at(FACTORY);
        let minutes: Vec<u64> = runs.iter().map(|r| r.duration.as_secs() / 60).collect();
        assert_eq!(minutes, [3, 3, 2, 5], "{answer}");
        // Between the answer and the verdict nothing was asked.
        let asked = scene.env.consults();
        let reasons: Vec<_> = asked.iter().take(2).map(|c| c.reasons.clone()).collect();
        let passed = vec![ConsultReason::TrialPassed];
        assert_eq!(reasons[0], [ConsultReason::Interrupted], "{answer}");
        assert!(reasons.get(1).is_none_or(|r| *r == passed), "{reasons:?}");
    }
}
