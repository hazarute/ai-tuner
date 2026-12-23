//! Rare chains: a crash, a restart, a missing knob or a lost answer at a time
//! at which something else had just happened.

use std::time::{Duration, Instant};

use aituner_ai::TrialOutcome;
use aituner_brain::{ExecOutcome, Interrupt, Session};
use aituner_schema::{EventKind, KnobId, TestMode};

use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_PPT, REAL_TDC, RealHwd, RealHwdOptions, RunFault, restart_real_hwd};

/// Every phase is done and the user is away; `kept` is what the cores hold.
async fn monitoring(kept: &[(u8, i32)], edit: impl FnOnce(&mut Session)) -> Scene {
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_TDC], Vec::new()).await;
    let kept: Vec<(String, i32)> = kept.iter().map(|(n, v)| (co(*n), *v)).collect();
    let kept: Vec<(&str, i32)> = kept.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    keep_real_step(&scene.hwd, &kept).await;
    let mut session = scene.session(&[REAL_TDC], ALL_CORE).await;
    session.phase_index = 1;
    session.done_knobs = vec![id(REAL_TDC)];
    edit(&mut session);
    scene.save(&session);
    scene.away();
    scene
}

/// The computer starts again, after an orderly shutdown or a crash.
async fn boots(scene: Scene, clean: bool, boot: &str) -> Scene {
    boots_without(scene, clean, boot, None).await
}

/// [`boots`], this time without the knob of `core`.
async fn boots_without(mut scene: Scene, clean: bool, boot: &str, core: Option<u8>) -> Scene {
    if clean {
        scene.hwd.hwd.lock().await.shutdown();
    }
    let opts = RealHwdOptions {
        hide_knob: core.map(co),
        ..RealHwdOptions::default()
    };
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

/// Keeps a power limit of `watts` by hand while the core is not busy.
fn keep_limit(hwd: &RealHwd, watts: i32) {
    let mut core = hwd.hwd.try_lock().expect("the daemon is free");
    let now = Instant::now();
    core.apply_candidate(&[change(REAL_PPT, watts)], now)
        .unwrap();
    core.promote_candidate(now).unwrap();
    core.tick(now + Duration::from_secs(1));
}

/// The logical CPUs of the single-core runs from run `from` on.
fn tested(scene: &Scene, from: usize) -> Vec<u32> {
    let runs = scene.bench.runs();
    runs[from..].iter().filter_map(|run| run.cpu).collect()
}

fn crashed(scene: &Scene) -> Vec<KnobId> {
    let trials = scene.env.trials().into_iter();
    let crashed = trials.filter(|t| t.outcome == TrialOutcome::Crashed);
    crashed.map(|t| t.knob).collect()
}

// The re-test of the kept values.

/// A limit is changed in the first run of the re-test and the computer goes
/// down in the second.
async fn changed_and_crashed(edit: impl FnOnce(&mut Session)) -> Scene {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| {
        s.co_recheck = true;
        edit(s);
    })
    .await;
    let hwd = scene.hwd.hwd.clone();
    scene.bench.on_run(Box::new(move |index, _| {
        if index == 0 {
            let mut core = hwd.try_lock().expect("free during a run");
            let now = Instant::now();
            core.apply_candidate(&[change(REAL_PPT, 900)], now).unwrap();
            core.promote_candidate(now).unwrap();
        }
    }));
    scene.bench.fault_at(1, RunFault::Crash);
    let ended = run_until_crash(scene.spawn()).await;
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    scene.bench.on_run(Box::new(|_, _| ()));
    boots(scene, false, "boot-1").await
}

#[tokio::test]
async fn a_crash_after_a_limit_changed_in_a_retest_leaves_every_core_to_test() {
    let scene = changed_and_crashed(|_| ()).await;
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, 2), [0, 1]);
    assert!(!scene.env.session().co_recheck);
    assert_eq!(scene.lkg(&co(0)).await, -4);
    assert_eq!(scene.lkg(&co(1)).await, -4);
}

#[tokio::test]
async fn a_crash_after_a_limit_changed_in_the_follow_up_leaves_every_core_to_test() {
    let scene = changed_and_crashed(|s| {
        s.co_recheck_done = vec![id(&co(1))];
        s.co_recheck_kept = vec![change(&co(0), -5)];
    })
    .await;
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, 2), [0, 1]);
    assert!(!scene.env.session().co_recheck);
    // Only what the crashed run loaded is blamed.
    assert_eq!(crashed(&scene), [id(&co(0))]);
}

#[tokio::test]
async fn a_core_away_when_the_retest_becomes_due_is_tested_when_it_returns() {
    // Nothing is due yet, so no value was stored for a test.
    let scene = monitoring(&[(0, -5), (1, -5)], |_| ()).await;
    hours(&scene, 1).await;
    let scene = boots_without(scene, true, "boot-1", Some(0)).await;
    keep_limit(&scene.hwd, 900);
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, 0), [1]);
    assert!(scene.env.session().co_recheck);
    let scene = boots(scene, true, "boot-2").await;
    let before = scene.bench.runs().len();
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, before), [0]);
    assert!(!scene.env.session().co_recheck);
    assert_eq!(scene.lkg(&co(0)).await, -5);
}

#[tokio::test]
async fn a_core_blamed_for_a_crash_while_it_is_away_is_still_tested_when_it_returns() {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| s.co_recheck = true).await;
    scene.bench.fault_at(0, RunFault::Crash);
    let ended = run_until_crash(scene.spawn()).await;
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    let scene = boots_without(scene, false, "boot-1", Some(0)).await;
    hours(&scene, 1).await;
    // Both were loaded: core 1 is back one step, core 0 is owed one.
    assert_eq!(crashed(&scene), [id(&co(0)), id(&co(1))]);
    assert_eq!(scene.lkg(&co(1)).await, -4);
    keep_limit(&scene.hwd, 900);
    let before = scene.bench.runs().len();
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, before), [1]);
    let scene = boots(scene, true, "boot-2").await;
    let before = scene.bench.runs().len();
    hours(&scene, 6).await;
    assert_eq!(scene.lkg(&co(0)).await, -4);
    assert_eq!(tested(&scene, before), [0]);
    assert!(!scene.env.session().co_recheck);
}

/// The brain ends after a limit changed in the test of core 0 alone, and at
/// its next start core 1 is away.
#[tokio::test]
async fn a_core_that_goes_away_after_a_limit_changed_in_the_follow_up_stays_due() {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| {
        s.co_recheck = true;
        s.co_recheck_done = vec![id(&co(1))];
        s.co_recheck_kept = vec![change(&co(0), -5)];
    })
    .await;
    let (hwd, user) = (scene.hwd.hwd.clone(), scene.user.clone());
    scene.bench.on_run(Box::new(move |index, _| {
        let mut core = hwd.try_lock().expect("free during a run");
        let now = Instant::now();
        if index == 0 {
            core.apply_candidate(&[change(REAL_PPT, 900)], now).unwrap();
            core.promote_candidate(now).unwrap();
        } else {
            user.set(aituner_platform::Activity::Active);
        }
    }));
    let h = scene.spawn();
    wait_for(|| scene.bench.runs().len() == 2 && !scene.env.session().co_recheck_running).await;
    h.close().await;
    scene.bench.on_run(Box::new(|_, _| ()));
    scene.away();
    let scene = boots_without(scene, true, "boot-1", Some(1)).await;
    let before = scene.bench.runs().len();
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, before), [0]);
    assert!(scene.env.session().co_recheck);
    let scene = boots(scene, true, "boot-2").await;
    let before = scene.bench.runs().len();
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, before), [1]);
}

/// The value of a core that was not offered was not on the hardware either: a
/// crash of such a boot is not its doing.
#[tokio::test]
async fn a_crash_of_a_boot_without_a_core_does_not_blame_it_and_leaves_it_due() {
    let scene = monitoring(&[(0, -5), (1, -5)], |_| ()).await;
    hours(&scene, 1).await;
    keep_limit(&scene.hwd, 900);
    let scene = boots_without(scene, true, "boot-1", Some(0)).await;
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, 0), [1]);
    let scene = boots(scene, false, "boot-2").await;
    let before = scene.bench.runs().len();
    hours(&scene, 6).await;
    assert_eq!(crashed(&scene), []);
    assert_eq!(scene.lkg(&co(0)).await, -5);
    assert_eq!(tested(&scene, before), [0]);
    assert!(!scene.env.session().co_recheck);
}

#[tokio::test]
async fn a_core_that_returns_at_factory_ends_the_retest() {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| {
        s.co_recheck = true;
        s.co_recheck_kept = vec![change(&co(0), -5), change(&co(1), -5)];
    })
    .await;
    let scene = boots_without(scene, true, "boot-1", Some(0)).await;
    hours(&scene, 6).await;
    assert!(scene.env.session().co_recheck);
    let scene = boots(scene, true, "boot-2").await;
    {
        let mut core = scene.hwd.hwd.lock().await;
        let now = Instant::now();
        core.apply_candidate(&[change(&co(0), 0)], now).unwrap();
        core.promote_candidate(now).unwrap();
    }
    hours(&scene, 1).await;
    let session = scene.env.session();
    assert!(!session.co_recheck);
    assert_eq!(session.co_recheck_kept, []);
}

/// A trial tests its value under the limits that are kept now.
#[tokio::test]
async fn a_core_value_kept_while_only_another_core_is_due_is_not_due_itself() {
    let core = co(2);
    let scene = Scene::new(TestMode::IdleOnly, &[&core], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(&co(0), -5), (&co(1), -5)]).await;
    let mut session = scene.session(&[&core], ALL_CORE).await;
    session.co_recheck = true;
    session.co_recheck_done = vec![id(&co(1))];
    session.co_recheck_kept = vec![change(&co(0), -5)];
    let mut trial = waiting_ppt_trial();
    trial.changes = vec![change(&core, -5)];
    trial.base = [(id(&core), 0)].into();
    trial.done_after = vec![id(&core)];
    trial.limit_trial = false;
    session.trial = Some(trial);
    scene.save(&session);
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(&core, -5)).await;
    h.close().await;
    let done = scene.env.session().co_recheck_done;
    assert_eq!(done, [id(&co(1)), id(&core)]);
}

#[tokio::test]
async fn a_factory_reset_ends_the_retest_of_a_core_that_is_away() {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| s.co_recheck = true).await;
    scene
        .bench
        .fault_at(0, RunFault::Cut(Interrupt::UserReturned));
    let h = scene.spawn();
    wait_for(|| !scene.bench.runs().is_empty()).await;
    h.close().await;
    let scene = boots_without(scene, true, "boot-1", Some(0)).await;
    hours(&scene, 6).await;
    assert!(scene.env.session().co_recheck);
    // It names the knob it cannot write, whose saved value it dropped.
    let named = scene.hwd.hwd.lock().await.factory_reset().unwrap_err();
    assert!(named.to_string().contains(&co(0)), "{named}");
    let h = scene.spawn();
    wait_for(|| scene.env.session().factory_reset_seen).await;
    h.close().await;
    let session = scene.env.session();
    assert!(!session.co_recheck);
    assert_eq!((session.co_recheck_kept, session.co_seen), (vec![], vec![]));
}

/// The daemon drops every kept value then, also those it does not offer.
#[tokio::test]
async fn an_acknowledged_guard_ends_the_retest_of_a_core_that_is_away() {
    let scene = monitoring(&[(1, -5)], |s| {
        s.co_recheck = true;
        s.co_recheck_done = vec![id(&co(1))];
        s.co_recheck_kept = vec![change(&co(0), -5)];
    })
    .await;
    scene.client.hide_knob(&co(0));
    scene.client.inject_event(EventKind::GuardAcknowledged);
    hours(&scene, 1).await;
    assert!(!scene.env.session().co_recheck);
}
