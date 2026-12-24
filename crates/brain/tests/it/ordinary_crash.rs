//! The computer goes down in ordinary use, with nothing but the kept values
//! on: each of them that is beyond factory goes back one step by itself.

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_brain::Session;
use aituner_schema::TestMode;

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
