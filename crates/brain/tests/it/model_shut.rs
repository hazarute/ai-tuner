//! The kept values are due to be tested again and the model cannot be asked:
//! whatever the reason, and whatever became of the trial that let the test go
//! first, the work that needs no model goes on.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aituner_ai::{AiError, CompletionRequest, Purpose};
use aituner_brain::{ProviderLookup, ProviderSource, Session};
use aituner_schema::{Goal, TestMode};

use crate::executor::START_MS;
use crate::late_errors::started_by_the_user;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::REAL_PPT;
use crate::two_weeks::{DAY, MINUTE, core_trial_that_never_fits, hourly, live};

/// Why the model cannot be asked: one reason for each way in which the brain
/// comes to know of it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Shut {
    /// Nothing is asked, until a while later.
    CallsUsedUp,
    NoKey,
    /// The same, until the user starts again.
    UselessBefore,
    ExamFailed,
    /// The call fails.
    Offline,
    UselessNow,
    /// What is needed to judge an answer cannot be read.
    HistoryUnreadable,
}

const EVERY_REASON: [Shut; 7] = [
    Shut::CallsUsedUp,
    Shut::NoKey,
    Shut::UselessBefore,
    Shut::ExamFailed,
    Shut::Offline,
    Shut::UselessNow,
    Shut::HistoryUnreadable,
];

impl Shut {
    fn answer(self, req: &CompletionRequest) -> Result<String, AiError> {
        match self {
            Self::UselessNow => Ok("no json".to_owned()),
            Self::Offline => Err(AiError::Unreachable("offline".to_owned())),
            _ => crate::executor::good_model(req),
        }
    }

    fn models(self) -> Option<ProviderSource> {
        (self == Self::NoKey)
            .then(|| -> ProviderSource { Arc::new(|| Box::pin(async { ProviderLookup::NoKey })) })
    }

    /// What is on record of it.
    fn note(self, scene: &Scene) {
        let store = scene.env.store();
        match self {
            Self::CallsUsedUp => use_calls_up(scene, 48),
            Self::ExamFailed => store
                .record_qualification("openrouter", "model", false, true, "no", START_MS)
                .unwrap(),
            Self::HistoryUnreadable => rusqlite::Connection::open(&scene.env.db)
                .unwrap()
                .execute_batch(
                    "INSERT INTO trials (at_ms, goal, knob, value, outcome)
                        VALUES (1, 'highest_performance', 'cpu.co.core1', -5, 'x');",
                )
                .unwrap(),
            _ => {}
        }
    }
}

/// `calls` of the first days are made already.
fn use_calls_up(scene: &Scene, calls: u32) {
    let store = scene.env.store();
    for day in 0..4 {
        for _ in 0..calls {
            let call = crate::qualification::call(Purpose::Plan, 0.0);
            let at = START_MS + day * DAY;
            store.record_call("openrouter", &call, at).unwrap();
        }
    }
}

/// What became of the trial that fitted no pause.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Trial {
    /// It is still there.
    Stuck,
    /// An answer put another in its place, or a start had it begin anew.
    Changed,
    /// It is judged or dropped, and the phase is open.
    Gone,
    /// The same, and every phase is done.
    Finished,
}

/// A brain whose kept values are due to be tested again, with a question that
/// is due soon.
async fn due(env: RealEnv, trial: Trial, edit: impl FnOnce(&mut Session)) -> Scene {
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    for value in [-5, -10] {
        keep_real_step(&hwd, &[(&co(0), value)]).await;
    }
    let scene = Scene::unstarted(env, hwd, TestMode::IdleOnly);
    let mut session = scene.session(&[&co(1)], ALL_CORE).await;
    core_trial_that_never_fits(&mut session);
    session.next_consult_minutes = Some(30);
    session.co_recheck = true;
    session.retest_first = trial != Trial::Finished;
    match trial {
        Trial::Stuck => {
            let trial = session.trial.as_mut().unwrap();
            trial.returns.in_a_row = 3;
            trial.returns.needs_ms = 5 * MINUTE;
        }
        Trial::Changed => {}
        Trial::Gone => session.trial = None,
        Trial::Finished => {
            session.trial = None;
            session.phase_index = 1;
        }
    }
    edit(&mut session);
    scene.save(&session);
    scene
}

/// Ten pauses of four minutes and then some of a quarter of an hour.
fn longer_in_the_end() -> Vec<(u64, u64)> {
    let mut pauses = hourly(4);
    for pause in pauses.iter_mut().skip(10) {
        pause.1 = pause.0 + 15;
    }
    pauses
}

async fn work_goes_on(trial: Trial) {
    let mut stalled = Vec::new();
    for shut in EVERY_REASON {
        let env = RealEnv::new(EN, move |req| shut.answer(req));
        let mut scene = due(env, trial, |s| {
            if shut == Shut::UselessBefore {
                s.invalid_answers = 3;
            }
        })
        .await;
        shut.note(&scene);
        scene.models = shut.models();
        let (loads, _) = live(&mut scene, longer_in_the_end(), 1, None).await;
        let session = scene.env.session();
        // What a model that failed its exam decided is not carried out, and a
        // trial cannot be judged without the history.
        let judged = !matches!(shut, Shut::ExamFailed | Shut::HistoryUnreadable);
        let has_trial = matches!(trial, Trial::Stuck | Trial::Changed);
        let passed = !(has_trial && judged) || scene.passed(&co(1), -5);
        if session.co_recheck || !passed {
            let retest = !session.co_recheck;
            stalled.push(format!(
                "{shut:?}: re-test {retest}, trial {passed}, {loads:?}"
            ));
        }
    }
    assert!(stalled.is_empty(), "{trial:?}: {stalled:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_beside_a_trial_that_fits_no_pause() {
    work_goes_on(Trial::Stuck).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_beside_a_trial_that_was_changed() {
    work_goes_on(Trial::Changed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_retest_goes_on_after_the_trial_that_let_it_go_first() {
    work_goes_on(Trial::Gone).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_retest_goes_on_once_every_phase_is_done() {
    work_goes_on(Trial::Finished).await;
}

/// The model gives another value a few times, and then it cannot be asked.
#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_after_answers_that_changed_the_trial() {
    let mut stalled = Vec::new();
    for (useless, answers) in [(false, 1), (false, 2), (true, 1), (true, 2)] {
        let count = AtomicUsize::new(0);
        let env = RealEnv::new(EN, move |req| {
            if req.purpose != Purpose::Decision {
                return crate::executor::good_model(req);
            }
            let count = count.fetch_add(1, Ordering::SeqCst);
            if useless && count >= answers {
                return Ok("no json".to_owned());
            }
            let value = [-3, -4, -5][count % 3];
            let text = decision_json(&[(&co(1), value)], &[], "try");
            let next = r#""next_consult_minutes":30"#;
            Ok(text.replace(r#""next_consult_minutes":5"#, next))
        });
        std::fs::write(env.dir.path().join("consult_pace"), "frequent").unwrap();
        let mut scene = due(env, Trial::Changed, |s| s.retest_first = false).await;
        if !useless {
            let store = scene.env.store();
            for day in 0..4 {
                let made = if day == 0 { 2 * answers } else { 0 };
                for _ in made..48 {
                    let call = crate::qualification::call(Purpose::Plan, 0.0);
                    let at = START_MS + day * DAY;
                    store.record_call("openrouter", &call, at).unwrap();
                }
            }
        }
        let (loads, _) = live(&mut scene, longer_in_the_end(), 1, None).await;
        let session = scene.env.session();
        let trials = scene.env.trials();
        let passed = trials
            .iter()
            .any(|t| t.outcome == aituner_ai::TrialOutcome::Passed);
        if session.co_recheck || !passed {
            let retest = !session.co_recheck;
            stalled.push(format!(
                "useless {useless} after {answers}: re-test {retest}, trial {passed}, {loads:?}"
            ));
        }
    }
    assert!(stalled.is_empty(), "{stalled:#?}");
}

/// A start has the trial begin anew, and one after a stop finds none: the
/// re-test keeps its turn in both.
#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_after_a_start_with_the_calls_used_up() {
    for stopped in [false, true] {
        let env = RealEnv::new(EN, crate::executor::good_model);
        let mut scene = due(env, Trial::Stuck, |s| s.user_stopped = stopped).await;
        use_calls_up(&scene, 48);
        started_by_the_user(&scene, Goal::HighestPerformance).await;
        let session = scene.env.session();
        assert!(session.retest_first && session.co_recheck, "{stopped}");
        let returns = session.trial.map(|t| t.returns.in_a_row);
        assert_eq!(returns, (!stopped).then_some(0), "{stopped}");
        let (loads, _) = live(&mut scene, longer_in_the_end(), 1, None).await;
        assert!(!scene.env.session().co_recheck, "{stopped}: {loads:?}");
        assert!(stopped || scene.passed(&co(1), -5), "{loads:?}");
    }
}

/// A limit trial that waits goes first until it fits no pause either.
#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_beside_a_limit_trial_that_waits() {
    for trial in [Trial::Stuck, Trial::Changed, Trial::Gone] {
        let env = RealEnv::new(EN, crate::executor::good_model);
        let mut scene = due(env, trial, |s| {
            let mut plan = s.plan.take().unwrap();
            plan.phases[0].knobs.push(id(REAL_PPT));
            s.plan = Some(plan);
            s.load_trial = Some(waiting_ppt_trial());
        })
        .await;
        use_calls_up(&scene, 48);
        let (loads, _) = live(&mut scene, longer_in_the_end(), 1, None).await;
        let case = format!("{trial:?}: {loads:?}");
        // The turn is over once the re-test is made. The limit that is kept
        // then makes another one due.
        assert!(!scene.env.session().retest_first, "{case}");
        assert!(scene.passed(REAL_PPT, 900), "{case}");
        assert!(trial == Trial::Gone || scene.passed(&co(1), -5), "{case}");
    }
}

/// Another knob of the phase is not offered, which holds back every question
/// that is not urgent.
#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_while_a_knob_of_the_phase_is_missing() {
    let mut stalled = Vec::new();
    for trial in [Trial::Stuck, Trial::Changed, Trial::Gone] {
        for retest in [false, true] {
            let env = RealEnv::new(EN, crate::executor::good_model);
            let scene = due(env, trial, |s| {
                let mut plan = s.plan.take().unwrap();
                plan.phases[0].knobs.push(id(&co(2)));
                s.plan = Some(plan);
                s.co_recheck = retest;
                s.retest_first &= retest;
            })
            .await;
            let mut scene = crate::chains::boots_without(scene, true, "boot-1", Some(2)).await;
            let (loads, _) = live(&mut scene, longer_in_the_end(), 1, None).await;
            let session = scene.env.session();
            let passed = trial == Trial::Gone || scene.passed(&co(1), -5);
            if session.co_recheck || !passed {
                let done = !session.co_recheck;
                stalled.push(format!(
                    "{trial:?}, due {retest}: re-test {done}, trial {passed}, {loads:?}"
                ));
            }
        }
    }
    assert!(stalled.is_empty(), "{stalled:#?}");
}

/// The missing knob is the core that is due to be tested again: there is
/// nothing to test, and the trial goes on instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_trial_goes_on_while_the_core_of_the_due_retest_is_missing() {
    for trial in [Trial::Stuck, Trial::Changed] {
        let env = RealEnv::new(EN, crate::executor::good_model);
        let scene = due(env, trial, |s| {
            let mut plan = s.plan.take().unwrap();
            plan.phases[0].knobs.push(id(&co(0)));
            s.plan = Some(plan);
            s.co_recheck_kept = vec![change(&co(0), -10)];
        })
        .await;
        let mut scene = crate::chains::boots_without(scene, true, "boot-1", Some(0)).await;
        let (loads, _) = live(&mut scene, longer_in_the_end(), 1, None).await;
        assert!(scene.passed(&co(1), -5), "{trial:?}: {loads:?}");
        assert!(scene.env.session().co_recheck, "{trial:?}: {loads:?}");
    }
}
