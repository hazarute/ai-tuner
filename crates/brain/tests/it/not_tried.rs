//! A trial of a core, which is no limit trial, whose attempts cannot be
//! carried out: it leaves a record and a reason, and the user hears of it
//! where it goes on.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{ConsultContext, ConsultReason, Purpose, TrialOutcome};
use aituner_brain::Clock;
use aituner_schema::{ApiError, BrainStatus, Goal, RevertReason, TestMode};
use serde_json::Value;

use crate::executor::{START_MS, good_model};
use crate::killed::{starts_again, with_daemon};
use crate::late_errors::{deeper_trial, machine_check};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::limit_slot_ends::refuse_applies;
use crate::speed::locked;
use crate::support::*;

const DAY: Duration = Duration::from_secs(24 * 3600);
const LOAD: &str = r#"{"kind":"cpu_single_core_heavy","core":0,"minutes":1}"#;

/// The model proposes the same value of core 0 each time it is asked, in a
/// phase that runs `pattern`.
async fn stubborn(pattern: &str) -> Scene {
    let env = RealEnv::new(EN, |req| match req.purpose {
        Purpose::Decision => Ok(decision_json(&[(&co(0), -5)], &[], "again").replace(
            r#""next_consult_minutes":5"#,
            r#""next_consult_minutes":120"#,
        )),
        _ => good_model(req),
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let scene = Scene::unstarted(env, hwd, TestMode::IdleOnly);
    let mut session = scene.session(&[&co(0)], pattern).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    scene.away();
    scene
}

/// Why the values were not tried, as a consultation was told.
fn why(consult: &ConsultContext) -> Option<String> {
    let told = serde_json::to_value(&consult.rejections).unwrap();
    let told = told.as_array().unwrap().iter();
    let mut told = told.filter(|r| r["kind"] == "trial_not_run");
    let first = told.next()?;
    let values = serde_json::json!([{"knob": co(0), "value": -5}]);
    assert_eq!(first["values"], values);
    assert_eq!(told.next(), None);
    first["why"].as_str().map(str::to_owned)
}

fn trouble(status: &BrainStatus) -> Option<String> {
    let status = serde_json::to_value(status).unwrap();
    status
        .get("trial_trouble")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

type Break = fn(&Scene);

#[tokio::test]
async fn a_trial_that_cannot_be_run_is_recorded_and_told_with_its_reason() {
    let cases: [(&str, &str, TrialOutcome, Break); 4] = [
        ("load_failed", LOAD, TrialOutcome::Interrupted, |scene| {
            scene.bench.on_fault(Box::new(|_, run, _| {
                run.load.then(|| RunFault::Error("no bench".into()))
            }));
        }),
        ("log_unreadable", LOAD, TrialOutcome::Untested, |scene| {
            // Only the look before the apply.
            let db = scene.env.db.clone();
            scene.bench.on_log(Box::new(move |_| {
                let store = aituner_brain::HistoryStore::open(&db).unwrap();
                let trial = store.load_session().unwrap().and_then(|s| s.trial);
                trial.is_some_and(|t| t.applied_ms.is_none())
            }));
        }),
        ("log_unreadable", LOAD, TrialOutcome::Interrupted, |scene| {
            scene
                .bench
                .on_log(Box::new(|cpu| cpu.value_of(&co(0)) == -5));
        }),
        ("refused", LOAD, TrialOutcome::Untested, |scene| {
            let error = ApiError::Hardware {
                message: "busy".into(),
                wrote: Some(false),
            };
            refuse_applies(scene, error, None);
        }),
    ];
    for (name, pattern, outcome, set_up) in cases {
        let scene = stubborn(pattern).await;
        set_up(&scene);
        let h = scene.spawn();
        wait_for(|| trouble(&h.status.borrow()).is_some()).await;
        let status = trouble(&h.status.borrow()).unwrap();
        pass_time(&h, 3 * DAY).await;
        h.close().await;
        let asked = scene.env.consults();
        let case = format!("{name} {outcome:?}: {}", asked.len());
        assert!(
            status.contains("could not be carried out"),
            "{case}: {status}"
        );
        assert_eq!(why(&asked[0]), None, "{case}");
        for consult in &asked[1..] {
            assert_eq!(why(consult).as_deref(), Some(name), "{case}");
        }
        // Each attempt left a row, and told at once was only the first.
        let rows = scene.outcomes(&co(0), -5);
        assert!(rows.iter().all(|o| *o == outcome), "{case}: {rows:?}");
        assert!(rows.len() + 1 >= asked.len(), "{case}: {rows:?}");
        for (n, consult) in asked.iter().enumerate().skip(2) {
            assert_eq!(consult.reasons, [ConsultReason::Scheduled], "{case} {n}");
            assert!(consult.minutes_since_last_consult >= 120, "{case} {n}");
        }
        assert!(asked.len() > 4, "{case}");
        assert_eq!(scene.lkg(&co(0)).await, 0);
    }
}

/// What a verdict shows ends what the status says, and so does a start.
#[tokio::test]
async fn the_status_is_quiet_again_once_a_trial_is_judged() {
    let scene = stubborn(LOAD).await;
    let failing = Arc::new(Mutex::new(true));
    let fails = failing.clone();
    scene.bench.on_fault(Box::new(move |_, run, _| {
        let fails = run.load && *fails.lock().unwrap();
        fails.then(|| RunFault::Error("no bench".into()))
    }));
    let h = scene.spawn();
    wait_for(|| trouble(&h.status.borrow()).is_some()).await;
    // It is still said by a brain that starts anew.
    h.close().await;
    let h = scene.spawn();
    wait_for(|| trouble(&h.status.borrow()).is_some()).await;
    *failing.lock().unwrap() = false;
    wait_for(|| scene.passed(&co(0), -5)).await;
    wait_for(|| trouble(&h.status.borrow()).is_none()).await;
    h.close().await;
}

/// The model of a trial that waits fails its exam. Whoever is asked next
/// learns that it was not tried.
#[tokio::test]
async fn a_trial_of_a_model_that_failed_its_exam_is_told_to_the_next_one() {
    for limit in [false, true] {
        let scene = stubborn(LOAD).await;
        let mut session = scene.session(&[&co(0), REAL_PPT], LOAD).await;
        let mut trial = waiting_ppt_trial();
        trial.changes = vec![change(&co(0), -5)];
        trial.base = [(id(&co(0)), 0)].into();
        if limit {
            trial.changes.push(change(REAL_PPT, 900));
            trial.base.insert(id(REAL_PPT), 1000);
            session.load_trial = Some(trial);
        } else {
            trial.limit_trial = false;
            session.trial = Some(trial);
        }
        scene.save(&session);
        let store = scene.env.store();
        let verdict = |passed, at| {
            store
                .record_qualification("openrouter", "model", passed, true, "exam", at)
                .unwrap();
        };
        verdict(false, START_MS + 1);
        let h = scene.spawn();
        wait_for(|| {
            let session = scene.env.session();
            session.trial.is_none() && session.load_trial.is_none()
        })
        .await;
        h.close().await;
        assert_eq!(scene.applies(), 0);
        verdict(true, scene.env.clock.now_unix_ms());
        let h = scene.spawn();
        wait_for(|| !scene.env.consults().is_empty()).await;
        h.close().await;
        let told = serde_json::to_value(&scene.env.consults()[0].rejections).unwrap();
        assert_eq!(told[0]["kind"], "trial_not_run", "{limit}: {told}");
        assert_eq!(told[0]["why"], "exam_failed", "{limit}: {told}");
        assert_eq!(told[0]["values"][0]["value"], -5, "{limit}: {told}");
        let first = scene.env.trials()[0].outcome;
        assert_eq!(first, TrialOutcome::Untested, "{limit}");
    }
}

/// The computer is put to sleep under a trial of a core, which learns nothing
/// from it, as a limit trial does not.
#[tokio::test]
async fn a_sleep_under_a_core_trial_asks_nobody() {
    let scene = stubborn(LOAD).await;
    let nights = Arc::new(Mutex::new(0));
    let (hwd, slept) = (scene.hwd.hwd.clone(), nights.clone());
    scene.bench.on_fault(Box::new(move |_, run, _| {
        let mut nights = slept.lock().unwrap();
        if run.load && *nights < 5 {
            *nights += 1;
            let _ = locked(&hwd).revert_to_lkg(RevertReason::Sleep);
        }
        None
    }));
    let h = scene.spawn();
    wait_for(|| scene.passed(&co(0), -5)).await;
    h.close().await;
    assert_eq!(*nights.lock().unwrap(), 5);
    let asked = scene.env.consults();
    let reasons: Vec<_> = asked.iter().take(2).map(|c| c.reasons.clone()).collect();
    assert_eq!(reasons[0], [ConsultReason::PhaseStart]);
    let after = reasons.get(1).cloned().unwrap_or_default();
    assert!(!after.contains(&ConsultReason::Interrupted), "{after:?}");
}

/// Something else ends a trial that waits for the user to leave. Its values
/// are left as untested, the model reads why, and nothing more is asked.
#[tokio::test]
async fn a_waiting_trial_that_something_else_ends_leaves_a_record_and_its_reason() {
    use ConsultReason::{Crash, ErrorEvent, Monitoring};
    for (name, phase, away, crash, reason) in [
        ("error_logged", 0, true, false, ErrorEvent),
        ("error_logged", 0, false, false, ErrorEvent),
        ("error_logged", 1, false, false, Monitoring),
        ("computer_crashed", 0, false, true, Crash),
    ] {
        let case = format!("{name}, phase {phase}, away {away}");
        let scene = with_daemon(deeper_trial(TestMode::IdleOnly).await, true).await;
        let mut session = scene.env.session();
        session.phase_index = phase;
        session.last_event_seq = Some(scene.hwd.hwd.lock().await.status().last_event_seq);
        scene.save(&session);
        let scene = if crash {
            starts_again(scene, "boot-1", true).await
        } else {
            let at = scene.env.clock.now_unix_ms() + 1;
            scene.bench.push_error(machine_check(at, 0));
            scene.env.clock.advance(Duration::from_secs(5));
            scene
        };
        if away {
            scene.away();
        }
        let h = scene.spawn();
        wait_for(|| !scene.env.consults().is_empty()).await;
        h.close().await;
        let core = co(0);
        assert_eq!(
            scene.outcomes(&core, -10),
            [TrialOutcome::Untested],
            "{case}"
        );
        let asked = scene.env.consults();
        assert_eq!(asked.len(), 1, "{case}");
        assert_eq!(asked[0].reasons, [reason], "{case}");
        let told = serde_json::to_value(&asked[0].rejections).unwrap();
        let values = [change(&core, -10)];
        let expected = serde_json::json!([
            {"kind": "trial_not_run", "values": values, "why": name}
        ]);
        assert_eq!(told, expected, "{case}");
        assert_eq!(scene.env.session().trial, None, "{case}");
    }
}
