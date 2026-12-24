//! A load that ends the same way again and again although nothing dies and
//! nothing fails: it is made less and less often, and the model hears of it
//! once.

use std::sync::{Arc, Mutex};

use aituner_ai::{ConsultReason, NotRunReason, TrialOutcome};
use aituner_brain::{Clock, Command};
use aituner_schema::{EventKind, TestMode};

use crate::chains::{hours, waiting_beside_a_core};
use crate::deaths::{baseline_loads, no_baseline, told_at_once};
use crate::executor::{START_MS, until};
use crate::killed::{core_trial, tried, with_daemon};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_PPT, REAL_TDC, RunFault};

/// What ends a load without a word about the values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// The daemon stops as it was told to.
    Stopped,
    /// It logs that a value reads back wrong, and goes on.
    Mismatch,
}

/// Every load under a candidate ends `how`, except those that `spares`.
fn each_load_ends(
    scene: &Scene,
    how: How,
    mut spares: impl FnMut() -> bool + Send + 'static,
) -> Arc<Mutex<u32>> {
    let ends = Arc::new(Mutex::new(0));
    let (count, hwd, client) = (ends.clone(), scene.hwd.hwd.clone(), scene.client.clone());
    scene.bench.on_fault(Box::new(move |_, run, _| {
        if run.load
            && let Ok(mut core) = hwd.try_lock()
            && core.status().candidate_active
            && !spares()
        {
            *count.lock().unwrap() += 1;
            match how {
                How::Stopped => core.shutdown(),
                How::Mismatch => client.inject_event(EventKind::ReadbackMismatch {
                    knob: id(REAL_TDC),
                    wrote: 100,
                    read: 99,
                }),
            }
        }
        None
    }));
    ends
}

fn ends_well(scene: &Scene) {
    scene.bench.on_fault(Box::new(|_, _, _| None));
}

async fn without_reference() -> Scene {
    let scene = waiting_beside_a_core(Vec::new()).await;
    let mut session = scene.env.session();
    session.speed.reference = None;
    scene.save(&session);
    scene
}

#[tokio::test]
async fn a_load_that_ends_the_same_way_is_made_less_and_less_often() {
    let limit = (REAL_PPT.to_owned(), 900);
    let cases = [
        ("a limit trial", How::Stopped, limit.clone()),
        ("a limit trial", How::Mismatch, limit.clone()),
        ("a reference", How::Stopped, limit),
        ("a core trial", How::Stopped, (co(2), -5)),
        (
            "an idle test",
            How::Stopped,
            (co(2), tried(TestMode::NormalUse)),
        ),
    ];
    for (name, how, (knob, value)) in cases {
        let case = format!("{name}, {how:?}");
        let scene = match name {
            "a limit trial" => waiting_beside_a_core(Vec::new()).await,
            "a reference" => without_reference().await,
            "a core trial" => core_trial(TestMode::IdleOnly).await,
            _ => core_trial(TestMode::NormalUse).await,
        };
        let scene = with_daemon(scene, true).await;
        let ends = each_load_ends(&scene, how, || false);
        scene.away();
        // A new life of the brain does not begin the pauses anew.
        for _ in 0..4 {
            hours(&scene, 12).await;
        }
        let ends = *ends.lock().unwrap();
        assert!((8..=20).contains(&ends), "{case}: {ends} loads in two days");
        assert_eq!(told_at_once(&scene), 1, "{case}");
        let session = scene.env.session();
        assert!(session.load_deaths.iter().all(|d| d.deaths == 0), "{case}");
        let trials = scene.outcomes(&knob, value);
        assert!(
            trials
                .iter()
                .all(|o| matches!(o, TrialOutcome::Interrupted | TrialOutcome::Untested)),
            "{case}: {trials:?}"
        );
        if let Some(trial) = scene.waiting().filter(|_| how == How::Stopped) {
            assert_eq!(trial.not_run.why, Some(NotRunReason::TakenBack), "{case}");
            assert!(!trial.not_run.held, "{case}");
            let consults = scene.env.consults();
            let asked = consults
                .iter()
                .find(|c| c.reasons.contains(&ConsultReason::Interrupted));
            let told = asked.expect("asked").waiting_trial_not_run;
            assert_eq!(told, Some(NotRunReason::TakenBack), "{case}");
        }
        ends_well(&scene);
        hours(&scene, 12).await;
        assert!(scene.passed(&knob, value), "{case}: not tried again");
        assert!(scene.env.session().load_deaths.is_empty(), "{case}");
    }
}

/// A test that gets farther each time is no such load: each third load is cut,
/// so that each attempt finishes a run more, also after a warm-up.
#[tokio::test]
async fn a_load_that_ends_farther_each_time_is_not_put_off() {
    let scene = waiting_beside_a_core(Vec::new()).await;
    let mut session = scene.env.session();
    let patterns = vec![ALL_CORE; 16].join(",");
    let core = co(0);
    session.plan = scene
        .session(&[REAL_PPT, core.as_str()], &patterns)
        .await
        .plan;
    scene.save(&session);
    let scene = with_daemon(scene, true).await;
    let mut loads = 0;
    let ends = each_load_ends(&scene, How::Stopped, move || {
        loads += 1;
        loads % 3 != 0
    });
    scene.away();
    hours(&scene, 2).await;
    assert!(*ends.lock().unwrap() >= 8, "{ends:?}");
    let trials = scene.outcomes(REAL_PPT, 900);
    assert_eq!(
        trials.last(),
        Some(&TrialOutcome::Passed),
        "{ends:?}: {trials:?}"
    );
    assert_eq!(told_at_once(&scene), 0);
    ends_well(&scene);
}

/// The pause holds up nothing but its own trial, the status tells of it, and a
/// request to test now ends it.
#[tokio::test]
async fn a_request_to_test_now_ends_the_pause() {
    for limit in [true, false] {
        let scene = match limit {
            true => waiting_beside_a_core(Vec::new()).await,
            false => core_trial(TestMode::IdleOnly).await,
        };
        let scene = with_daemon(scene, true).await;
        let ends = each_load_ends(&scene, How::Stopped, || false);
        scene.away();
        hours(&scene, 30).await;
        let before = *ends.lock().unwrap();
        ends_well(&scene);
        let mut h = scene.spawn();
        let paused = |s: &aituner_schema::BrainStatus| match limit {
            true => s.limit_trial_wait.clone(),
            false => s.loads_held.clone(),
        };
        let said = until(&mut h, |s| paused(s).is_some()).await;
        let said = paused(&said).unwrap();
        assert!(said.contains("six hours"), "limit {limit}: {said}");
        assert!((8..=16).contains(&before), "limit {limit}: {before}");
        let asked = h.clock.now_unix_ms();
        h.send(Command::TestNow).await;
        let (knob, value) = match limit {
            true => (REAL_PPT.to_owned(), 900),
            false => (co(2), -5),
        };
        wait_for(|| scene.passed(&knob, value)).await;
        let took = h.clock.now_unix_ms() - asked;
        assert!(took < 3_600_000, "limit {limit}: {took}");
        h.close().await;
    }
}

/// A baseline whose runs only fail is left out of the plan in the end, and the
/// model is told why.
#[tokio::test]
async fn a_baseline_that_only_fails_is_left_out_of_the_plan() {
    let (scene, asked) = no_baseline().await;
    scene.bench.on_fault(Box::new(|_, run, _| {
        (run.phase_id == "baseline").then(|| RunFault::Error("no load".into()))
    }));
    scene.away();
    hours(&scene, 48).await;
    assert_eq!(baseline_loads(&scene), 6);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("\"baseline_failed\":true"), "{asked:?}");
    assert!(!asked[0].contains("\"baseline_ends_program\":true"));
    assert!(scene.env.session().plan.is_some());
}

/// So does the pause before the next try to measure the baseline.
#[tokio::test]
async fn a_request_to_test_now_ends_the_pause_of_the_baseline() {
    for asks in [false, true] {
        let (scene, _) = no_baseline().await;
        let mut session = scene.env.session();
        session.baseline_repeats.times = 5;
        session.baseline_repeats.since_ms = Some(START_MS);
        scene.save(&session);
        let (clock, began) = (scene.env.clock.clone(), Arc::new(Mutex::new(None)));
        let first = began.clone();
        scene.bench.on_run(Box::new(move |_, run| {
            if run.phase_id == "baseline" {
                let mut first = first.lock().unwrap();
                first.get_or_insert_with(|| clock.now_unix_ms() - START_MS);
            }
        }));
        scene.away();
        let h = scene.spawn();
        if asks {
            // It is there before the program looks at anything.
            h.send(Command::TestNow).await;
        }
        wait_for(|| began.lock().unwrap().is_some()).await;
        h.close().await;
        // The fifth pause is one of 160 seconds.
        let waited = began.lock().unwrap().unwrap();
        assert_eq!(waited < 160_000, asks, "{waited}");
    }
}
