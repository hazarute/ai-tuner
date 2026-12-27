//! The computer goes down in ordinary use, with nothing but the kept values
//! on: each of them that is beyond factory goes back one step by itself.

use std::time::Duration;

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_brain::{Command, Session};
use aituner_schema::{Goal, TestMode};

use crate::chains::hours;
use crate::killed::{starts_again, with_daemon};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_BOOST, REAL_PPT};

/// Two cores, a raised boost and a lowered power limit are kept, and the user
/// has been at the computer for an hour.
async fn in_use(mode: TestMode, edit: impl FnOnce(&mut Session)) -> Scene {
    let scene = Scene::new(mode, &[REAL_PPT], Vec::new()).await;
    for (knob, value) in [
        (co(0).as_str(), -5),
        (co(1).as_str(), -3),
        (REAL_PPT, 900),
        (REAL_BOOST, 5575),
        (REAL_BOOST, 5600),
    ] {
        keep_real_step(&scene.hwd, &[(knob, value)]).await;
    }
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    edit(&mut session);
    scene.save(&session);
    let scene = with_daemon(scene, true).await;
    hours(&scene, 1).await;
    scene
}

async fn kept(scene: &Scene) -> [i32; 4] {
    [
        scene.lkg(&co(0)).await,
        scene.lkg(&co(1)).await,
        scene.lkg(REAL_BOOST).await,
        scene.lkg(REAL_PPT).await,
    ]
}

const BEFORE: [i32; 4] = [-5, -3, 5600, 900];
const AFTER: [i32; 4] = [-4, -2, 5575, 900];

fn told_of_crashes(scene: &Scene) -> usize {
    let consults = scene.env.consults();
    let crash = consults
        .iter()
        .filter(|c| c.reasons.contains(&ConsultReason::Crash));
    crash.count()
}

fn monitoring(session: &mut Session) {
    session.phase_index = 1;
}

fn retest_due(session: &mut Session) {
    monitoring(session);
    session.co_recheck = true;
}

type Edit = fn(&mut Session);
const STATES: [(&str, Edit); 3] = [
    ("a phase is open", |_| ()),
    ("monitoring", monitoring),
    ("a re-test is due", retest_due),
];

#[tokio::test]
async fn a_crash_in_ordinary_use_takes_every_kept_value_back_one_step() {
    for mode in BOTH_MODES {
        for (state, edit) in STATES {
            let case = format!("{mode:?}, {state}");
            let scene = in_use(mode, edit).await;
            assert_eq!(kept(&scene).await, BEFORE, "{case}");
            let scene = starts_again(scene, "boot-1", true).await;
            hours(&scene, 1).await;
            assert_eq!(kept(&scene).await, AFTER, "{case}");
            for (knob, value) in [
                (co(0).as_str(), -5),
                (co(1).as_str(), -3),
                (REAL_BOOST, 5600),
            ] {
                let outcomes = scene.outcomes(knob, value);
                assert_eq!(outcomes, [TrialOutcome::Crashed], "{case}: {knob}");
            }
            // A lowered limit does not make the computer less stable.
            assert_eq!(scene.outcomes(REAL_PPT, 900), [], "{case}");
            assert_eq!(told_of_crashes(&scene), 1, "{case}");
            // Neither time nor another start of the brain costs a second step.
            hours(&scene, 3).await;
            assert_eq!(kept(&scene).await, AFTER, "{case}");
            assert_eq!(told_of_crashes(&scene), 1, "{case}");
        }
    }
}

#[tokio::test]
async fn a_second_crash_costs_a_second_step() {
    let scene = in_use(TestMode::NormalUse, monitoring).await;
    let scene = starts_again(scene, "boot-1", true).await;
    hours(&scene, 1).await;
    let scene = starts_again(scene, "boot-2", true).await;
    hours(&scene, 1).await;
    assert_eq!(kept(&scene).await, [-3, -1, 5550, 900]);
}

#[tokio::test]
async fn a_killed_daemon_and_an_orderly_restart_cost_no_step() {
    for (state, edit) in STATES {
        for (orderly, knows, boot) in [
            (false, true, "boot-0"),
            (false, false, "boot-0"),
            (true, true, "boot-1"),
        ] {
            let case = format!("{state}, orderly {orderly}, knows its boot {knows}");
            let scene = in_use(TestMode::NormalUse, edit).await;
            if orderly {
                scene.hwd.hwd.lock().await.shutdown();
            }
            let scene = starts_again(scene, boot, knows).await;
            hours(&scene, 1).await;
            assert_eq!(kept(&scene).await, BEFORE, "{case}");
            assert_eq!(told_of_crashes(&scene), 0, "{case}");
        }
    }
}

/// The crash of a trial says nothing about what is kept.
#[tokio::test]
async fn a_crash_of_a_core_trial_leaves_the_other_kept_values() {
    let scene = in_use(TestMode::IdleOnly, |_| ()).await;
    let mut session = scene.env.session();
    session.trial = Some(aituner_brain::PendingTrial {
        changes: vec![change(&co(2), -5)],
        base: [(id(&co(2)), 0)].into(),
        limit_trial: false,
        ..waiting_ppt_trial()
    });
    scene.save(&session);
    scene
        .bench
        .fault_at(scene.bench.runs().len(), crate::support::RunFault::Crash);
    scene.away();
    run_until_crash(scene.spawn()).await;
    let scene = starts_again(scene, "boot-1", true).await;
    hours(&scene, 1).await;
    assert_eq!(scene.outcomes(&co(2), -5), [TrialOutcome::Crashed]);
    assert_eq!(kept(&scene).await, BEFORE);
}

// While the user has stopped tuning.

/// [`in_use`], and the user has stopped tuning since.
async fn stopped(edit: impl FnOnce(&mut Session)) -> Scene {
    let scene = in_use(TestMode::NormalUse, edit).await;
    let mut session = scene.env.session();
    session.user_stopped = true;
    scene.save(&session);
    scene
}

/// Lets a brain at rest be there until `done`, and a while longer. Returns
/// what its status says of a crash.
async fn rests(scene: &Scene, done: impl Fn() -> bool) -> Option<String> {
    let h = scene.spawn();
    let limit = std::time::Instant::now() + Duration::from_secs(5);
    while !done() && std::time::Instant::now() < limit {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let status = serde_json::to_value(&*h.status.borrow()).unwrap();
    h.close().await;
    assert_eq!(status["stage"], "stopped");
    status
        .get("stopped_crash")
        .and_then(|text| Some(text.as_str()?.to_owned()))
}

fn steps_back(scene: &Scene) -> usize {
    let trials = scene.env.trials().into_iter();
    trials
        .filter(|t| t.outcome == TrialOutcome::SteppedBack)
        .count()
}

#[tokio::test]
async fn a_crash_while_tuning_is_stopped_takes_every_kept_value_back_one_step() {
    for (state, edit) in STATES {
        let scene = stopped(edit).await;
        let (asked, runs) = (
            scene.env.provider.requests().len(),
            scene.bench.runs().len(),
        );
        assert_eq!(rests(&scene, || true).await, None, "{state}");
        assert_eq!(kept(&scene).await, BEFORE, "{state}");
        let scene = starts_again(scene, "boot-1", true).await;
        let text = rests(&scene, || steps_back(&scene) == 3).await;
        assert_eq!(kept(&scene).await, AFTER, "{state}");
        for (knob, value) in [
            (co(0).as_str(), -5),
            (co(1).as_str(), -3),
            (REAL_BOOST, 5600),
        ] {
            let outcomes = scene.outcomes(knob, value);
            assert_eq!(outcomes, [TrialOutcome::Crashed], "{state}: {knob}");
        }
        let text = text.expect("the status tells of the crash");
        for part in ["crashed", "went back one step", "still stopped"] {
            assert!(text.contains(part), "{state}: {text}");
        }
        // It goes on being said, and nothing is done a second time.
        assert_eq!(rests(&scene, || true).await, Some(text), "{state}");
        let scene = starts_again(scene, "boot-1", true).await;
        assert!(rests(&scene, || true).await.is_some(), "{state}");
        assert_eq!(kept(&scene).await, AFTER, "{state}");
        // Tuning stays stopped.
        assert!(scene.env.session().user_stopped, "{state}");
        assert_eq!(scene.env.provider.requests().len(), asked, "{state}");
        assert_eq!(scene.bench.runs().len(), runs, "{state}");

        // The model hears of it once the user starts, and no step is added.
        let h = scene.spawn();
        let test_mode = TestMode::NormalUse;
        let goal = Goal::HighestPerformance;
        h.send(Command::Start { goal, test_mode }).await;
        pass_time(&h, 3 * HOUR).await;
        let status = serde_json::to_value(&*h.status.borrow()).unwrap();
        h.close().await;
        assert_eq!(status.get("stopped_crash"), None, "{state}");
        assert_eq!(kept(&scene).await, AFTER, "{state}");
        assert_eq!(told_of_crashes(&scene), 1, "{state}");
    }
}

#[tokio::test]
async fn each_crash_while_tuning_is_stopped_costs_a_step_and_a_killed_daemon_none() {
    let scene = stopped(monitoring).await;
    let scene = starts_again(scene, "boot-0", true).await;
    assert_eq!(rests(&scene, || true).await, None);
    assert_eq!(kept(&scene).await, BEFORE);
    scene.hwd.hwd.lock().await.shutdown();
    let scene = starts_again(scene, "boot-1", true).await;
    assert_eq!(rests(&scene, || true).await, None);
    assert_eq!(kept(&scene).await, BEFORE);
    let scene = starts_again(scene, "boot-2", true).await;
    rests(&scene, || steps_back(&scene) == 3).await;
    assert_eq!(kept(&scene).await, AFTER);
    let scene = starts_again(scene, "boot-3", true).await;
    rests(&scene, || steps_back(&scene) == 6).await;
    assert_eq!(kept(&scene).await, [-3, -1, 5550, 900]);
}

/// The service is not ready, or does not take the step at first.
#[tokio::test]
async fn a_step_back_while_tuning_is_stopped_is_taken_once_the_service_can() {
    let not_ready = ["status", "events_since", "knobs"];
    let not_taken = ["reserve_candidate", "apply_candidate"];
    for method in not_ready.into_iter().chain(not_taken) {
        let scene = stopped(monitoring).await;
        let scene = starts_again(scene, "boot-1", true).await;
        scene.client.set_failing(method, true);
        rests(&scene, || true).await;
        assert_eq!(kept(&scene).await, BEFORE, "{method}");
        let h = scene.spawn();
        let calls = scene.client.count(method);
        wait_for(|| scene.client.count(method) > calls + 2).await;
        scene.client.set_failing(method, false);
        wait_for(|| steps_back(&scene) == 3).await;
        h.close().await;
        rests(&scene, || true).await;
        assert_eq!(kept(&scene).await, AFTER, "{method}");
        assert_eq!(steps_back(&scene), 3, "{method}");
    }
}

/// Where no boot can be told from another, a stop changes nothing in what a
/// death of the service is taken for.
#[tokio::test]
async fn an_unknown_boot_counts_while_tuning_is_stopped_as_it_does_otherwise() {
    let mut found = Vec::new();
    for user_stopped in [false, true] {
        let scene = in_use(TestMode::NormalUse, monitoring).await;
        let mut session = scene.env.session();
        session.user_stopped = user_stopped;
        scene.save(&session);
        let scene = starts_again(scene, "boot-0", false).await;
        scene.bench.forget_boot();
        match user_stopped {
            true => drop(rests(&scene, || steps_back(&scene) == 3).await),
            false => hours(&scene, 1).await,
        }
        found.push(kept(&scene).await);
    }
    assert_eq!(found[0], AFTER);
    assert_eq!(found[1], found[0]);
}

/// With every value at factory there is nothing to step back, and nothing of
/// the kind is said. The user reads it in the language they chose.
#[tokio::test]
async fn the_status_says_what_the_crash_came_to_in_the_users_language() {
    for (lang, stays, stepped) in [
        (EN, "nothing", "went back one step"),
        (aituner_ai::Lang::Tr, "hiçbir", "bir adım geri alındı"),
    ] {
        for at_factory in [true, false] {
            let env = RealEnv::new(lang, scripted(Vec::new()));
            let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
            let scene = Scene::on(env, hwd, TestMode::NormalUse, &[REAL_PPT]).await;
            if !at_factory {
                keep_real_step(&scene.hwd, &[(&co(0), -5)]).await;
            }
            let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
            session.phase_index = 1;
            scene.save(&session);
            let scene = with_daemon(scene, true).await;
            hours(&scene, 1).await;
            let mut session = scene.env.session();
            session.user_stopped = true;
            scene.save(&session);
            let scene = starts_again(scene, "boot-1", true).await;
            let steps = usize::from(!at_factory);
            let heard = || scene.env.session().heard_in.as_deref() == Some("boot-1");
            let text = rests(&scene, || heard() && steps_back(&scene) == steps).await;
            let text = text.expect("the status tells of the crash");
            let says = |part: &str| text.contains(part);
            assert_eq!(says(stays), at_factory, "{text}");
            assert_eq!(says(stepped), !at_factory, "{text}");
        }
    }
}

/// Whoever shows the status writes its own sentences in that language too.
#[tokio::test]
async fn the_status_names_the_language_of_the_user() {
    for (lang, language) in [
        (EN, aituner_schema::Language::En),
        (aituner_ai::Lang::Tr, aituner_schema::Language::Tr),
    ] {
        let env = RealEnv::new(lang, scripted(Vec::new()));
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        let scene = Scene::on(env, hwd, TestMode::NormalUse, &[REAL_PPT]).await;
        let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
        session.user_stopped = true;
        scene.save(&session);
        let h = scene.spawn();
        wait_for(|| h.status.borrow().goal.is_some()).await;
        assert_eq!(h.status.borrow().language, language);
        h.close().await;
    }
}
