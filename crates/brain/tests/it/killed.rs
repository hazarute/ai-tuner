//! The hardware daemon alone is killed while the computer goes on: nothing
//! failed, whatever was on the hardware. The attempt is repeated, but not
//! without end where the attempt itself may be what kills the daemon.

use aituner_ai::{ConsultContext, ConsultReason, TrialOutcome};
use aituner_brain::{BenchRun, Clock, Interrupt, PendingTrial, Session};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::{RevertReason, TestMode};

use crate::chains::{ends_before_the_revert, hours, monitoring, waiting_beside_a_core};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_PPT, RealHwdOptions, RunFault, restart_real_hwd};
use crate::usage::{FakeUse, Reading};

/// The daemon of this version, which knows its boot, and the previous one,
/// which takes its own death for a crash of the computer.
const DAEMONS: [bool; 2] = [true, false];

pub(crate) async fn starts_again(scene: Scene, boot: &str, knows: bool) -> Scene {
    let opts = RealHwdOptions {
        boot: knows.then(|| boot.into()),
        ..RealHwdOptions::default()
    };
    starts_with(scene, boot, opts).await
}

pub(crate) async fn starts_with(mut scene: Scene, boot: &str, opts: RealHwdOptions) -> Scene {
    scene.hwd = restart_real_hwd(scene.hwd, scene.env.dir.path(), opts).await;
    scene.bench.set_cpu(scene.hwd.cpu.clone());
    scene.bench.set_boot(boot);
    scene
}

/// The daemon is of this version from here on, if it `knows` its boot.
pub(crate) async fn with_daemon(scene: Scene, knows: bool) -> Scene {
    scene.hwd.hwd.lock().await.shutdown();
    starts_again(scene, "boot-0", knows).await
}

/// The daemon alone is killed.
pub(crate) async fn killed(scene: Scene, knows: bool) -> Scene {
    let scene = starts_again(scene, "boot-0", knows).await;
    scene.bench.on_fault(Box::new(|_, _, _| None));
    scene
}

/// The brain ends in the first run under load.
async fn ends_under_load(scene: &Scene) {
    let h = scene.spawn();
    let brain = h.task.abort_handle();
    cut_first_load(scene, RunFault::Cut(Interrupt::UserReturned), move || {
        brain.abort()
    });
    scene.away();
    wait_for(|| h.task.is_finished()).await;
}

async fn killed_under_load(scene: Scene, knows: bool) -> Scene {
    ends_under_load(&scene).await;
    killed(scene, knows).await
}

fn told_of_a_crash(scene: &Scene) -> bool {
    let consults = scene.env.consults();
    consults
        .iter()
        .any(|c| c.reasons.contains(&ConsultReason::Crash))
}

/// The waiting limit trial passes in the end, and nothing is held against it
/// or the kept core.
async fn assert_nothing_failed(scene: Scene, case: &str) {
    scene.away();
    hours(&scene, 24).await;
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert!(
        !outcomes.contains(&TrialOutcome::Crashed),
        "{case}: {outcomes:?}"
    );
    assert_eq!(outcomes.last(), Some(&TrialOutcome::Passed), "{case}");
    assert_eq!(scene.lkg(&co(0)).await, -5, "{case}");
    assert_eq!(scene.env.session().limit_failures, 0, "{case}");
    assert!(!told_of_a_crash(&scene), "{case}");
}

#[tokio::test]
async fn a_daemon_killed_after_the_user_cut_a_limit_trial_is_no_crash() {
    for knows in DAEMONS {
        let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, knows).await;
        cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), || ());
        ends_before_the_revert(&scene).await;
        let scene = killed(scene, knows).await;
        assert_nothing_failed(scene, &format!("knows its boot {knows}")).await;
    }
}

#[tokio::test]
async fn a_daemon_killed_before_it_answered_an_apply_is_no_crash() {
    for knows in DAEMONS {
        let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, knows).await;
        scene.client.lose_next_reply("apply_candidate");
        ends_before_the_revert(&scene).await;
        let scene = killed(scene, knows).await;
        assert_nothing_failed(scene, &format!("knows its boot {knows}")).await;
    }
}

#[tokio::test]
async fn a_daemon_killed_under_a_running_limit_trial_is_no_crash() {
    for knows in DAEMONS {
        let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, knows).await;
        let scene = killed_under_load(scene, knows).await;
        assert_nothing_failed(scene, &format!("knows its boot {knows}")).await;
    }
}

/// What [`core_trial`] tries: in normal use only a step toward stability is
/// tried without a load of the plan.
pub(crate) fn tried(mode: TestMode) -> i32 {
    match mode {
        TestMode::IdleOnly => -5,
        TestMode::NormalUse => -3,
    }
}

/// A core trial, which in normal use waits to be tested while the user is away.
pub(crate) async fn core_trial(mode: TestMode) -> Scene {
    let core = co(2);
    let mut scene = Scene::new(mode, &[&core], Vec::new()).await;
    scene.cpu_use = Some(FakeUse::new(&scene.env.clock, |_| Reading::Idle));
    let trial = PendingTrial {
        changes: vec![change(&core, tried(mode))],
        limit_trial: false,
        ..waiting_ppt_trial()
    };
    let from = |value| [(id(&core), value)].into();
    if mode == TestMode::NormalUse {
        keep_real_step(&scene.hwd, &[(&core, -5)]).await;
    }
    let mut session = scene.session(&[&core], ALL_CORE).await;
    match mode {
        TestMode::IdleOnly => {
            session.trial = Some(PendingTrial {
                base: from(0),
                ..trial
            });
        }
        TestMode::NormalUse => {
            session.deferred_trial = Some(PendingTrial {
                base: from(-5),
                ..trial
            });
        }
    }
    scene.save(&session);
    scene
}

#[tokio::test]
async fn a_core_trial_is_repeated_after_its_daemon_was_killed() {
    for mode in BOTH_MODES {
        let scene = with_daemon(core_trial(mode).await, true).await;
        let scene = killed_under_load(scene, true).await;
        hours(&scene, 12).await;
        let outcomes = scene.outcomes(&co(2), tried(mode));
        assert_eq!(outcomes.last(), Some(&TrialOutcome::Passed), "{mode:?}");
        assert!(!outcomes.contains(&TrialOutcome::Crashed), "{mode:?}");
        assert_eq!(scene.lkg(&co(2)).await, tried(mode), "{mode:?}");
        assert!(!told_of_a_crash(&scene), "{mode:?}");
    }
}

/// The daemon of the previous version notes the value as failed, and refuses
/// it from then on; the brain records no crash.
#[tokio::test]
async fn a_core_trial_is_no_crash_where_the_daemon_takes_it_for_one() {
    for mode in BOTH_MODES {
        let scene = with_daemon(core_trial(mode).await, false).await;
        let scene = killed_under_load(scene, false).await;
        hours(&scene, 12).await;
        let outcomes = scene.outcomes(&co(2), tried(mode));
        assert!(!outcomes.contains(&TrialOutcome::Crashed), "{outcomes:?}");
        assert!(!told_of_a_crash(&scene), "{mode:?}");
    }
}

pub(crate) fn due(hold: bool) -> impl FnOnce(&mut Session) {
    move |session| {
        session.co_recheck = true;
        if hold {
            session.co_recheck_hold.since_ms = Some(crate::executor::START_MS);
        }
    }
}

#[tokio::test]
async fn a_daemon_killed_while_a_retest_is_due_blames_no_kept_value() {
    for knows in DAEMONS {
        for held in [false, true] {
            let case = format!("knows its boot {knows}, held {held}");
            let scene = monitoring(&[(0, -5), (1, -5)], due(held)).await;
            let scene = with_daemon(scene, knows).await;
            scene.back();
            hours(&scene, 1).await;
            assert!(scene.env.session().co_recheck, "{case}");
            let scene = killed(scene, knows).await;
            scene.away();
            hours(&scene, 72).await;
            for core in [0, 1] {
                assert_eq!(scene.lkg(&co(core)).await, -5, "{case}");
                assert_eq!(scene.outcomes(&co(core), -5), [], "{case}");
            }
            assert!(!scene.env.session().co_recheck, "{case}: never made");
            assert!(retest_loads(&scene) > 0, "{case}: over without a load");
        }
    }
}

pub(crate) fn retest_loads(scene: &Scene) -> usize {
    let runs = scene.bench.runs();
    runs.iter().filter(|r| r.phase_id == "co_recheck").count()
}

/// A crash of the computer, and one that cannot be told from it, stay one.
#[tokio::test]
async fn another_boot_or_an_unknown_one_is_a_crash() {
    for unknown in [false, true] {
        let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, true).await;
        cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), || ());
        ends_before_the_revert(&scene).await;
        let boot = if unknown { "boot-0" } else { "boot-1" };
        let scene = starts_again(scene, boot, !unknown).await;
        if unknown {
            scene.bench.forget_boot();
        }
        scene.away();
        hours(&scene, 12).await;
        let outcomes = scene.outcomes(REAL_PPT, 900);
        assert_eq!(outcomes.last(), Some(&TrialOutcome::Crashed), "{unknown}");
        assert_eq!(scene.lkg(&co(0)).await, -2, "{unknown}");
        assert_eq!(scene.env.session().limit_failures, 1, "{unknown}");
    }
}

/// The brain ends in the new boot before it could take up what the daemon
/// logged of the crash: that boot is not one it has heard the log in.
#[tokio::test]
async fn a_crash_stays_one_for_a_brain_that_ended_before_it_took_it_up() {
    let scene = with_daemon(monitoring(&[(0, -5)], due(false)).await, true).await;
    scene.back();
    hours(&scene, 1).await;
    let scene = starts_again(scene, "boot-1", true).await;
    scene.client.set_failing("knobs", true);
    hours(&scene, 1).await;
    scene.client.set_failing("knobs", false);
    hours(&scene, 1).await;
    assert_eq!(scene.outcomes(&co(0), -5), [TrialOutcome::Crashed]);
    assert_eq!(scene.lkg(&co(0)).await, -4);
}

/// A machine check of the time the trial was on is still its failure.
#[tokio::test]
async fn an_error_before_the_daemon_was_killed_is_still_judged() {
    let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, true).await;
    ends_under_load(&scene).await;
    scene.bench.push_error(KernelError {
        at_unix_ms: scene.env.clock.now_unix_ms(),
        kind: KernelErrorKind::Mce,
        line: "mce: [Hardware Error]: CPU 0".into(),
        cpu: Some(0),
    });
    let scene = killed(scene, true).await;
    hours(&scene, 12).await;
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert!(outcomes.contains(&TrialOutcome::Mce), "{outcomes:?}");
    assert!(!outcomes.contains(&TrialOutcome::Passed), "{outcomes:?}");
}

/// The candidate goes off as by a daemon that was killed and is back before
/// the run is judged, at every load under a candidate.
fn every_load_kills_the_daemon(scene: &Scene) {
    let (client, hwd) = (scene.client.clone(), scene.hwd.hwd.clone());
    let mut starts = 0;
    scene.bench.on_fault(Box::new(move |_, run, _| {
        if run.load
            && let Ok(mut core) = hwd.try_lock()
            && core.status().candidate_active
        {
            starts += 1;
            client.pretend_restarted(&format!("start-{starts}"));
            core.revert_to_lkg(RevertReason::Shutdown).unwrap();
        }
        None
    }));
}

/// How often a trial that `sets` was applied in two days in which each of its
/// loads takes the daemon down, and how often the model was asked over it.
async fn two_days_of_deaths(scene: Scene) -> (usize, usize) {
    every_load_kills_the_daemon(&scene);
    scene.away();
    hours(&scene, 48).await;
    let consults = scene.env.consults();
    let over_deaths = |c: &&ConsultContext| c.reasons != [ConsultReason::Scheduled];
    let counts = (scene.applies(), consults.iter().filter(over_deaths).count());
    // The hook holds the daemon.
    scene.bench.on_fault(Box::new(|_, _, _| None));
    counts
}

#[tokio::test]
async fn a_load_that_kills_the_daemon_each_time_does_not_loop() {
    let (applies, asked) = two_days_of_deaths(core_trial(TestMode::IdleOnly).await).await;
    assert!((2..=4).contains(&applies), "a core trial: {applies}");
    assert!(asked <= 4, "a core trial: {asked}");

    let (applies, asked) = two_days_of_deaths(core_trial(TestMode::NormalUse).await).await;
    assert!((2..=4).contains(&applies), "an idle test: {applies}");
    assert!(asked <= 6, "an idle test: {asked}");

    let scene = waiting_beside_a_core(Vec::new()).await;
    let (applies, asked) = two_days_of_deaths(scene).await;
    assert!((2..=4).contains(&applies), "a limit trial: {applies}");
    assert!(asked <= 6, "a limit trial: {asked}");
}

/// The brain works for six hours or until the load that `kills` it and the
/// daemon, which start again.
async fn six_hours_or_death(
    scene: Scene,
    mut kills: impl FnMut(&BenchRun) -> bool + Send + 'static,
) -> Scene {
    let h = scene.spawn();
    let brain = h.task.abort_handle();
    scene.bench.on_fault(Box::new(move |_, run, _| {
        let dies = run.load && kills(run);
        if dies {
            brain.abort();
        }
        dies.then_some(RunFault::Cut(Interrupt::UserReturned))
    }));
    let end = h.clock.now_unix_ms() + 6 * 3_600_000;
    wait_for(|| h.task.is_finished() || h.clock.now_unix_ms() > end).await;
    if !h.task.is_finished() {
        h.close().await;
    }
    // What decides may hold the daemon.
    scene.bench.on_fault(Box::new(|_, _, _| None));
    killed(scene, true).await
}

/// The same where the brain ends with the daemon, which leaves only what is
/// stored to count by.
#[tokio::test]
async fn deaths_are_counted_over_restarts_of_the_brain() {
    for (name, mut scene) in [
        ("a core trial", core_trial(TestMode::IdleOnly).await),
        ("an idle test", core_trial(TestMode::NormalUse).await),
        ("a limit trial", waiting_beside_a_core(Vec::new()).await),
    ] {
        scene = with_daemon(scene, true).await;
        scene.away();
        for _ in 0..8 {
            let hwd = scene.hwd.hwd.clone();
            scene = six_hours_or_death(scene, move |_| {
                hwd.try_lock()
                    .is_ok_and(|core| core.status().candidate_active)
            })
            .await;
        }
        let applies = scene.applies();
        assert!((2..=4).contains(&applies), "{name}: {applies} applies");
    }
}

/// A re-test ends though the daemon dies with it: the loads that were made
/// before count, and what is kept is blamed for nothing.
#[tokio::test]
async fn a_retest_ends_though_the_daemon_dies_with_it() {
    let mut scene = with_daemon(monitoring(&[(0, -5), (1, -5)], due(false)).await, true).await;
    for _ in 0..6 {
        let mut loads = 0;
        scene = six_hours_or_death(scene, move |_| {
            loads += 1;
            loads == 2
        })
        .await;
    }
    hours(&scene, 12).await;
    assert!(!scene.env.session().co_recheck);
    assert_eq!(scene.lkg(&co(0)).await, -5);
    assert!(retest_loads(&scene) <= 12, "{}", retest_loads(&scene));
}
