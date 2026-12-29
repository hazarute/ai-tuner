//! Rare chains: a crash, a restart, a missing knob or a lost answer at a time
//! at which something else had just happened.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::{AiError, ConsultReason, NotRunReason, TrialOutcome};
use aituner_brain::{Clock, Command, ExecOutcome, Interrupt, OwedStepBack, PendingTrial, Session};
use aituner_schema::{EventKind, Goal, KnobId, RevertReason, TestMode, WaitReason};

use crate::kept_gain::without_gain;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::limit_slot_ends::{not_yet, refuse_applies, trip};
use crate::support::{REAL_PPT, REAL_TDC, RealHwd, RealHwdOptions, RunFault, restart_real_hwd};
use crate::usage::{FakeUse, Reading};

/// Every phase is done and the user is away; `kept` is what the cores hold.
pub(crate) async fn monitoring(kept: &[(u8, i32)], edit: impl FnOnce(&mut Session)) -> Scene {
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
pub(crate) async fn boots_without(
    mut scene: Scene,
    clean: bool,
    boot: &str,
    core: Option<u8>,
) -> Scene {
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

pub(crate) async fn hours(scene: &Scene, count: u32) {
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
    let runs = without_gain(&runs[from..]);
    runs.iter().filter_map(|run| run.cpu).collect()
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

fn seen(scene: &Scene) -> Vec<(KnobId, i32)> {
    let seen = scene.env.session().co_seen.into_iter();
    seen.map(|core| (core.knob, core.value)).collect()
}

/// What somebody keeps by hand while the brain runs is known to it, like what
/// it starts with: a first value, a deeper one, factory, and one after a
/// factory reset.
#[tokio::test]
async fn a_core_value_kept_by_hand_is_known_while_the_core_is_away() {
    let scene = monitoring(&[(1, -5)], |_| ()).await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    let core = co(0);
    for value in [-5, -8, 0] {
        keep_real_step(&scene.hwd, &[(&core, value)]).await;
        pass_time(&h, HOUR).await;
        let kept = (value != 0).then(|| (id(&core), value));
        let known = seen(&scene)
            .into_iter()
            .find(|(knob, _)| *knob == id(&core));
        assert_eq!(known, kept);
    }
    // The daemon does not answer as the value is kept.
    scene.client.set_failing("knobs", true);
    keep_real_step(&scene.hwd, &[(&core, -5)]).await;
    pass_time(&h, HOUR).await;
    scene.client.set_failing("knobs", false);
    pass_time(&h, 24 * HOUR).await;
    h.close().await;
    assert!(seen(&scene).contains(&(id(&core), -5)));

    let scene = boots_without(scene, true, "boot-1", Some(0)).await;
    keep_limit(&scene.hwd, 900);
    hours(&scene, 6).await;
    assert!(scene.env.session().co_recheck);
    let scene = boots(scene, true, "boot-2").await;
    let before = scene.bench.runs().len();
    hours(&scene, 6).await;
    assert_eq!(tested(&scene, before), [0]);
}

/// Another goal keeps the values of the cores, and a factory reset does not.
#[tokio::test]
async fn a_new_goal_and_a_factory_reset_leave_what_is_known_of_the_cores_right() {
    let scene = monitoring(&[(1, -5)], |_| ()).await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.send(Command::Start {
        goal: Goal::CoolPerformance,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    pass_time(&h, HOUR).await;
    assert_eq!(seen(&scene), [(id(&co(1)), -5)]);
    scene.hwd.hwd.lock().await.factory_reset().unwrap();
    wait_for(|| scene.env.session().factory_reset_seen).await;
    assert_eq!(seen(&scene), []);
    h.close().await;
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
    // Core 1 was on, and what is on in a crash goes back one step.
    assert_eq!(crashed(&scene), [id(&co(1))]);
    assert_eq!(scene.lkg(&co(1)).await, -4);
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

// A request to test now while the model cannot be asked.

/// The API key is refused from the first question on.
fn refuse_the_key(scene: &mut Scene) {
    let refused = (0..500).map(|_| Err(AiError::Auth)).collect();
    scene.env.provider = Arc::new(crate::trial::consulting(refused));
}

/// The re-test is due for core 0 alone, which is away, and a trial that was
/// put off waits.
#[tokio::test]
async fn test_now_goes_before_a_due_retest_that_cannot_run() {
    let core = co(2);
    let mut scene = monitoring(&[(0, -5), (2, -5)], |s| {
        s.test_mode = TestMode::NormalUse;
        s.plan = Some(plan_with(
            Goal::HighestPerformance,
            s.test_mode,
            &[&co(2)],
            ALL_CORE,
        ));
        s.co_recheck = true;
        s.co_recheck_done = vec![id(&co(2))];
        s.co_recheck_kept = vec![change(&co(0), -5)];
        s.pending_reasons = vec![ConsultReason::ErrorEvent];
        s.deferred_trial = Some(PendingTrial {
            changes: vec![change(&co(2), -3)],
            base: [(id(&co(2)), -5)].into(),
            limit_trial: false,
            ..waiting_ppt_trial()
        });
    })
    .await;
    scene.back();
    refuse_the_key(&mut scene);
    let scene = boots_without(scene, true, "boot-1", Some(0)).await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert_eq!(scene.applies(), 0);
    h.send(Command::TestNow).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.lkg(&core).await, -3);
    assert!(scene.env.session().co_recheck);
}

#[tokio::test]
async fn test_now_runs_a_limit_trial_before_a_due_retest_that_waits_for_the_user() {
    for reason in [ConsultReason::Scheduled, ConsultReason::ErrorEvent] {
        let mut scene = monitoring(&[(0, -5)], |s| {
            s.plan = Some(plan_with(
                Goal::HighestPerformance,
                s.test_mode,
                &[REAL_PPT],
                ALL_CORE,
            ));
            s.co_recheck = true;
            s.pending_reasons = vec![reason];
            s.load_trial = Some(waiting_ppt_trial());
        })
        .await;
        scene.back();
        refuse_the_key(&mut scene);
        let h = scene.spawn();
        pass_time(&h, HOUR).await;
        assert_eq!(scene.applies(), 0);
        h.send(Command::TestNow).await;
        pass_time(&h, HOUR).await;
        h.close().await;
        assert!(scene.passed(REAL_PPT, 900), "{reason:?}");
    }
}

/// Nobody can tell there who is away, so in idle-only mode the model is never
/// asked: an error it was to hear of must not end what the user asks for.
#[tokio::test]
async fn each_request_to_test_now_is_tried_where_the_model_is_never_asked() {
    for mode in BOTH_MODES {
        let mut scene = Scene::new(mode, &[REAL_PPT], Vec::new()).await;
        scene.gate = false;
        let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
        session.load_trial = Some(waiting_ppt_trial());
        scene.save(&session);
        refuse_applies(&scene, not_yet(), None);
        let h = scene.spawn();
        for request in 1..=4 {
            h.send(Command::TestNow).await;
            pass_time(&h, 8 * HOUR).await;
            // One attempt for each, and none on its own.
            assert_eq!(scene.applies(), request, "{mode:?}");
        }
        scene.client.set_refusing_none("apply_candidate");
        h.send(Command::TestNow).await;
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

// The end of an attempt that the daemon has not heard of yet.

/// `PPT 900` waits next to a tuned core.
pub(crate) async fn waiting_beside_a_core(answers: Vec<String>) -> Scene {
    let core = co(0);
    let knobs = [REAL_PPT, core.as_str()];
    let scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    keep_real_step(&scene.hwd, &[(&core, -5)]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    scene.save(&session);
    scene
}

/// The brain ends as it asks for the candidate to be taken back, which the
/// daemon never hears of.
pub(crate) async fn ends_before_the_revert(scene: &Scene) {
    let h = scene.spawn();
    let brain = h.task.abort_handle();
    scene.client.set_failing("revert", true);
    scene
        .client
        .on_call("revert", Box::new(move || brain.abort()));
    scene.away();
    wait_for(|| h.task.is_finished()).await;
    assert_eq!(scene.client.count("revert"), 1);
    scene.client.set_failing("revert", false);
    scene.client.on_call("revert", Box::new(|| ()));
    scene.bench.on_fault(Box::new(|_, _, _| None));
}

/// [`ends_before_the_revert`], and the computer crashes.
async fn crashes_before_the_revert(scene: Scene) -> Scene {
    ends_before_the_revert(&scene).await;
    boots(scene, false, "boot-1").await
}

async fn assert_the_crash_is_the_trials(scene: Scene) {
    scene.away();
    hours(&scene, 12).await;
    assert_eq!(scene.waiting(), None);
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert_eq!(outcomes.last(), Some(&TrialOutcome::Crashed));
    // As after any crash of a limit trial.
    assert_eq!(scene.lkg(&co(0)).await, -2);
    assert_eq!(scene.env.session().limit_failures, 1);
}

#[tokio::test]
async fn a_crash_before_the_revert_of_a_cut_limit_trial_is_blamed_on_it() {
    let scene = waiting_beside_a_core(Vec::new()).await;
    cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), || ());
    let scene = crashes_before_the_revert(scene).await;
    assert_the_crash_is_the_trials(scene).await;
}

#[tokio::test]
async fn a_crash_after_an_apply_whose_answer_was_lost_is_blamed_on_the_trial() {
    let scene = waiting_beside_a_core(Vec::new()).await;
    scene.client.lose_next_reply("apply_candidate");
    let scene = crashes_before_the_revert(scene).await;
    assert_the_crash_is_the_trials(scene).await;
}

#[tokio::test]
async fn a_core_away_after_the_crash_is_stepped_back_for_a_cut_limit_trial_too() {
    let scene = waiting_beside_a_core(Vec::new()).await;
    cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), || ());
    let scene = crashes_before_the_revert(scene).await;
    let scene = boots_without(scene, true, "boot-1", Some(0)).await;
    scene.away();
    hours(&scene, 1).await;
    let scene = boots(scene, true, "boot-2").await;
    assert_the_crash_is_the_trials(scene).await;
}

#[tokio::test]
async fn a_trip_is_not_blamed_on_a_limit_trial_that_replaced_the_attempted_one() {
    let scene = waiting_beside_a_core(vec![propose(&[(REAL_PPT, 950)])]).await;
    cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), || ());
    ends_before_the_revert(&scene).await;
    // The model is asked in the very step that takes the candidate off, after
    // that step has read the events.
    let mut session = scene.env.session();
    session.pending_reasons = vec![ConsultReason::Scheduled];
    scene.save(&session);
    scene.back();
    let overheat = overheat(&scene);
    let once = std::sync::Mutex::new(Some(()));
    scene.client.on_call(
        "revert",
        Box::new(move || {
            if once.lock().unwrap().take().is_some() {
                overheat();
            }
        }),
    );
    let h = scene.spawn();
    wait_for(|| scene.waiting_changes() == Some(vec![change(REAL_PPT, 950)])).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_PPT, 950), []);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 950)]));
}

#[tokio::test]
async fn a_trip_after_the_daemon_took_the_candidate_back_is_not_blamed_on_the_trial() {
    let scene = waiting_beside_a_core(Vec::new()).await;
    cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), || ());
    ends_before_the_revert(&scene).await;
    {
        let mut core = scene.hwd.hwd.lock().await;
        core.revert_to_lkg(RevertReason::HeartbeatLost).unwrap();
    }
    // Read together with the event of the revert, and after it.
    scene.client.inject_event(trip());
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert!(
        !scene
            .outcomes(REAL_PPT, 900)
            .contains(&TrialOutcome::Thermal)
    );
}

/// The daemon sees a temperature over the limit once.
pub(crate) fn overheat(scene: &Scene) -> impl Fn() + Send + Sync + use<> {
    let (cpu, core) = (scene.hwd.cpu.clone(), scene.hwd.hwd.clone());
    move || {
        let mut core = core.try_lock().expect("the daemon is free");
        cpu.set_metric("cpu.temp_c", 99.0);
        core.tick(Instant::now());
        cpu.set_metric("cpu.temp_c", 50.0);
    }
}

/// The daemon takes the candidate back over the temperature in the first run
/// under load, and the user comes back in the same moment. A `silent` daemon
/// does not say what it logged from then on.
fn trips_as_the_user_returns(scene: &Scene, silent: bool) {
    let (user, client) = (scene.user.clone(), scene.client.clone());
    let overheat = overheat(scene);
    cut_first_load(scene, RunFault::Cut(Interrupt::UserReturned), move || {
        overheat();
        client.set_failing("events_since", silent);
        user.set(aituner_platform::Activity::Active);
    });
}

#[tokio::test]
async fn a_trip_as_the_user_returns_is_what_the_history_says_of_the_values() {
    let core = co(2);
    let co_trial = |interruptions, lacking_cores: Option<Vec<u32>>| PendingTrial {
        changes: vec![change(&core, -3)],
        base: [(id(&core), -5)].into(),
        limit_trial: false,
        interruptions,
        lacking_whole: lacking_cores.as_ref().map(|_| false),
        lacking_cores,
        ..waiting_ppt_trial()
    };
    for (case, silent) in [
        ("slot", false),
        ("slot", true),
        ("first return", false),
        ("third return", false),
        ("third return", true),
        ("idle test", false),
        ("idle test", true),
    ] {
        let mode = match case {
            "idle test" => TestMode::NormalUse,
            _ => TestMode::IdleOnly,
        };
        let knobs = [REAL_PPT, core.as_str()];
        let mut scene = Scene::new(mode, &knobs, Vec::new()).await;
        scene.cpu_use = Some(FakeUse::new(&scene.env.clock, |_| Reading::Idle));
        // On the way back, which may be tried in either mode.
        keep_real_step(&scene.hwd, &[(&core, -5)]).await;
        let mut session = scene.session(&knobs, ALL_CORE).await;
        match case {
            "slot" => session.load_trial = Some(waiting_ppt_trial()),
            "first return" => session.trial = Some(co_trial(0, None)),
            "third return" => session.trial = Some(co_trial(2, None)),
            _ => session.deferred_trial = Some(co_trial(0, Some(vec![2]))),
        }
        scene.save(&session);
        trips_as_the_user_returns(&scene, silent);
        scene.away();
        let h = scene.spawn();
        wait_for(|| scene.applies() == 1).await;
        pass_time(&h, HOUR).await;
        scene.client.set_failing("events_since", false);
        pass_time(&h, HOUR).await;
        h.close().await;
        let outcomes: Vec<_> = scene.env.trials().iter().map(|t| t.outcome).collect();
        assert_eq!(outcomes.last(), Some(&TrialOutcome::Thermal), "{case}");
        // A daemon that does not answer leaves the trip for later.
        assert!(silent || outcomes.len() == 1, "{case}: {outcomes:?}");
        let session = scene.env.session();
        let left = (&session.trial, &session.load_trial, &session.deferred_trial);
        assert_eq!(left, (&None, &None, &None), "{case} silent={silent}");
    }
}

// An apply whose answer does not say what became of it.

/// The daemon carries out every apply, and none of its answers arrives.
fn lose_every_answer_to_an_apply(scene: &Scene) {
    let client = Arc::downgrade(&scene.client);
    scene.client.on_call(
        "apply_candidate",
        Box::new(move || {
            if let Some(client) = client.upgrade() {
                client.lose_next_reply("apply_candidate");
            }
        }),
    );
}

#[tokio::test]
async fn an_apply_whose_answer_is_lost_each_time_is_not_repeated_for_ever() {
    // Of the trial itself and of the measurement of the reference before it.
    for measured in [true, false] {
        let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
        let h = match measured {
            true => h,
            false => {
                h.close().await;
                let mut session = scene.env.session();
                session.speed.reference = None;
                scene.save(&session);
                scene.spawn()
            }
        };
        lose_every_answer_to_an_apply(&scene);
        scene.away();
        pass_time(&h, 12 * HOUR).await;
        // As with any other attempt that could not be carried out.
        assert_eq!(scene.applies(), 3, "measured={measured}");
        assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
        assert_eq!(scene.outcomes(REAL_PPT, 900), []);
        let told = scene.env.consults();
        let mut told = told.iter().filter_map(|c| c.waiting_trial_not_run);
        assert_eq!(told.next_back(), Some(NotRunReason::NoAnswer));
        // The next absence, with a daemon that answers.
        scene.client.on_call("apply_candidate", Box::new(|| ()));
        scene.back();
        pass_time(&h, HOUR).await;
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

#[tokio::test]
async fn a_trial_without_a_slot_ends_when_every_answer_to_its_apply_is_lost() {
    let core = co(2);
    let scene = Scene::new(TestMode::IdleOnly, &[&core], Vec::new()).await;
    let mut session = scene.session(&[&core], ALL_CORE).await;
    session.trial = Some(PendingTrial {
        changes: vec![change(&core, -5)],
        base: [(id(&core), 0)].into(),
        limit_trial: false,
        ..waiting_ppt_trial()
    });
    scene.save(&session);
    lose_every_answer_to_an_apply(&scene);
    scene.away();
    let h = scene.spawn();
    pass_time(&h, 6 * HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 3);
    assert!(scene.env.session().trial.is_none());
    assert_eq!(scene.lkg(&core).await, 0);
}

#[tokio::test]
async fn a_failed_write_is_no_refusal_for_a_daemon_that_can_log_nothing() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    scene.client.lose_events(|_| true);
    let cpu = scene.hwd.cpu.clone();
    scene
        .client
        .on_call("apply_candidate", Box::new(move || cpu.fail_next_write()));
    scene.away();
    wait_for(|| scene.waiting().is_none() && scene.env.session().trial.is_none()).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 1);
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Rejected]);
}

// A step back that waits for its core.

/// Core 0 is away, and it is owed a step back if `owed`.
async fn a_core_away(owed: bool, edit: impl FnOnce(&mut Session)) -> Scene {
    let scene = monitoring(&[(0, -5), (1, -5)], |s| {
        if owed {
            s.owed_step_backs = vec![OwedStepBack {
                knob: id(&co(0)),
                kept: -5,
                target: Default::default(),
            }];
        }
        edit(s);
    })
    .await;
    scene.client.hide_knob(&co(0));
    scene
}

/// Waiting for the core costs a few readings of the knob list and nothing
/// else: the looks for errors keep their pace and the session is not written.
#[tokio::test]
async fn a_step_back_owed_for_a_core_that_is_away_is_waited_for_quietly() {
    let mut without = None;
    for owed in [false, true] {
        let scene = a_core_away(owed, |_| ()).await;
        let db = rusqlite::Connection::open(&scene.env.db).unwrap();
        db.execute_batch(
            "CREATE TABLE writes (n INTEGER);
             CREATE TRIGGER count_i AFTER INSERT ON session BEGIN INSERT INTO writes VALUES (1); END;
             CREATE TRIGGER count_u AFTER UPDATE ON session BEGIN INSERT INTO writes VALUES (1); END;",
        )
        .unwrap();
        let looks = Arc::new(Mutex::new(0));
        let count = looks.clone();
        scene.bench.on_log(Box::new(move |_| {
            *count.lock().unwrap() += 1;
            false
        }));
        hours(&scene, 6).await;
        let writes = "SELECT count(*) FROM writes";
        let writes: u32 = db.query_row(writes, [], |row| row.get(0)).unwrap();
        let calls = |method| scene.client.count(method);
        let looks = *looks.lock().unwrap();
        let seen = [
            calls("status"),
            calls("events_since"),
            looks,
            writes as usize,
        ];
        let knobs = calls("knobs");
        println!("owed {owed}: status, events, looks, writes {seen:?}, knob lists {knobs}");
        let Some((before, few)) = without.replace((seen, knobs)) else {
            assert!(looks >= 60, "{looks}");
            continue;
        };
        for (with, without) in seen.into_iter().zip(before) {
            assert!(with <= without + 8, "{seen:?} {before:?}");
        }
        // One in each round, and those of the growing pause.
        assert!(knobs <= few + looks + 12, "{knobs} {few}");
        // It is found with no other reason to read the list.
        scene.client.show_hidden_knob();
        hours(&scene, 1).await;
        assert_eq!(scene.lkg(&co(0)).await, -4);
        assert!(scene.env.session().owed_step_backs.is_empty());
    }
}

/// With the pause grown long, any reading of the list that shows the core has
/// its value stepped back at once.
#[tokio::test]
async fn a_core_seen_again_has_its_value_stepped_back_at_once() {
    for reading in 20..26 {
        // The re-test of the core that is away has the list read as well.
        let scene = a_core_away(true, |s| {
            s.co_recheck = true;
            s.co_recheck_done = vec![id(&co(1))];
            s.co_recheck_kept = vec![change(&co(0), -5)];
        })
        .await;
        let (client, clock) = (scene.client.clone(), scene.env.clock.clone());
        let back = Arc::new(Mutex::new((0, None)));
        let seen = back.clone();
        let show = move || {
            let mut seen = seen.lock().unwrap();
            seen.0 += 1;
            if seen.0 == reading {
                seen.1 = Some(clock.now_unix_ms());
                client.show_hidden_knob();
            }
        };
        scene.client.on_call("knobs", Box::new(show));
        let clock = scene.env.clock.clone();
        let taken = Arc::new(Mutex::new(None));
        let first = taken.clone();
        let apply = move || {
            let now = clock.now_unix_ms();
            first.lock().unwrap().get_or_insert(now);
        };
        scene.client.on_call("apply_candidate", Box::new(apply));
        hours(&scene, 6).await;
        let back = back.lock().unwrap().1.expect("read so often");
        let taken = taken.lock().unwrap().expect("stepped back");
        assert_eq!(taken - back, 0, "reading {reading}");
        assert_eq!(scene.lkg(&co(0)).await, -4);
    }
}

/// However seldom the looks for errors are, a value that is to go is not left
/// on a core that came back for longer than five minutes.
#[tokio::test]
async fn a_core_that_comes_back_unannounced_is_seen_within_five_minutes() {
    // With another core due, the test of it waits for the user to go away.
    for waits in [false, true] {
        let mut scene = a_core_away(true, |s| s.co_recheck = waits).await;
        scene.back();
        scene.looks = Some(HOUR);
        let looks = Arc::new(Mutex::new(0));
        let count = looks.clone();
        scene.bench.on_log(Box::new(move |_| {
            *count.lock().unwrap() += 1;
            false
        }));
        let clock = scene.env.clock.clone();
        let taken = Arc::new(Mutex::new(None));
        let first = taken.clone();
        let apply = move || {
            let now = clock.now_unix_ms();
            first.lock().unwrap().get_or_insert(now);
        };
        scene.client.on_call("apply_candidate", Box::new(apply));
        // A wait passes at once here, so what counts is how far apart the
        // readings of the list are.
        let clock = scene.env.clock.clone();
        let gaps = Arc::new(Mutex::new((clock.now_unix_ms(), 0)));
        let seen = gaps.clone();
        let read = move || {
            let (now, mut seen) = (clock.now_unix_ms(), seen.lock().unwrap());
            *seen = (now, seen.1.max(now - seen.0));
        };
        scene.client.on_call("knobs", Box::new(read));
        let h = scene.spawn();
        pass_time(&h, 6 * HOUR + HOUR / 4).await;
        let longest = gaps.lock().unwrap().1;
        assert!(longest <= 5 * 60_000, "waits {waits}: {longest} ms");
        let back = scene.env.clock.now_unix_ms();
        scene.client.show_hidden_knob();
        pass_time(&h, HOUR).await;
        h.close().await;
        let after = taken.lock().unwrap().expect("stepped back") - back;
        assert!(after <= 5 * 60_000, "waits {waits}: {after} ms");
        let looks = *looks.lock().unwrap();
        assert!((1..=10).contains(&looks), "waits {waits}: {looks}");
    }
}

/// After a start or a wake-up the daemon may need a few tries until the kept
/// values are on the hardware. What runs before that is no test of them.
#[tokio::test]
async fn nothing_is_tested_before_the_kept_values_are_on_the_hardware() {
    let scene = monitoring(&[(0, -5)], |s| s.co_recheck = true).await;
    scene.client.pretend_kept_values_pending(true);
    let loads = || scene.bench.runs().iter().filter(|r| r.load).count();
    let h = scene.spawn();
    let waiting = || h.status.borrow().waiting == Some(WaitReason::HwdUnavailable);
    wait_for(|| waiting() || loads() > 0).await;
    pass_time(&h, Duration::from_secs(60)).await;
    assert_eq!(loads(), 0);
    scene.client.pretend_kept_values_pending(false);
    pass_time(&h, HOUR).await;
    h.close().await;
    assert!(loads() > 0);
    assert!(!scene.env.session().co_recheck);
}
