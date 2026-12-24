//! How often the model is asked while its answers bring nothing to try.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use aituner_ai::{ConsultContext, Purpose};
use aituner_schema::{Goal, Plan, TestMode};

use crate::executor::good_model;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_BOOST, REAL_PPT, RealBench};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// `answer` with `plan` as the new plan.
fn revising(answer: &str, plan: &Plan) -> String {
    let plan = serde_json::to_string(plan).unwrap();
    answer.replace(
        r#""explain""#,
        &format!(r#""plan_revision":{plan},"explain""#),
    )
}

/// The questions of a day in which every decision is what `answer` makes of
/// its number and context, and the most of them that came at once, one after
/// the other, without a load or a minute between them.
async fn a_day(
    mode: TestMode,
    knob: &str,
    away: bool,
    edit: impl FnOnce(&mut aituner_brain::Session),
    answer: impl Fn(usize, &ConsultContext) -> String + Send + Sync + 'static,
) -> (usize, usize) {
    let asked = Arc::new(AtomicUsize::new(0));
    let bench: Arc<OnceLock<RealBench>> = Arc::default();
    let seen: Arc<std::sync::Mutex<Vec<(usize, bool)>>> = Arc::default();
    let (count, runs, notes) = (asked.clone(), bench.clone(), seen.clone());
    let env = RealEnv::new(EN, move |req| {
        if req.purpose != Purpose::Decision {
            return good_model(req);
        }
        let n = count.fetch_add(1, Ordering::SeqCst);
        // Asked without end: what is left of the day is not waited for.
        if n > 400 {
            return Err(aituner_ai::AiError::Auth);
        }
        let loads = runs.get().unwrap().runs().iter().filter(|r| r.load).count();
        let context: ConsultContext = embedded(req);
        let at_once = context.minutes_since_last_consult == 0;
        notes.lock().unwrap().push((loads, at_once));
        Ok(answer(n, &context))
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::CoolQuiet).await;
    let scene = Scene::on(env, hwd, mode, &[knob]).await;
    let _ = bench.set(scene.bench.clone());
    let mut session = scene.env.session();
    session.goal = Goal::CoolQuiet;
    session.plan.as_mut().unwrap().goal = Goal::CoolQuiet;
    edit(&mut session);
    scene.save(&session);
    if away {
        scene.away();
    }
    let h = scene.spawn();
    pass_time(&h, DAY).await;
    h.close().await;
    let seen = seen.lock().unwrap();
    let at_once = seen.chunk_by(|a, b| a.0 == b.0 && b.1);
    let in_a_row = at_once.map(<[_]>::len).max();
    (seen.len(), in_a_row.unwrap_or(0))
}

#[tokio::test(flavor = "multi_thread")]
async fn another_value_with_other_tests_is_run_before_the_next_question() {
    for away in [false, true] {
        for mode in BOTH_MODES {
            for marked in [false, true] {
                let edit = |_: &mut aituner_brain::Session| {};
                let (asked, in_a_row) = a_day(mode, REAL_PPT, away, edit, move |n, ctx| {
                    let odd = i32::try_from(n % 2).unwrap();
                    let value = 900 - odd * 10;
                    let answer = match marked {
                        true => decision_json(&[], &[(REAL_PPT, value)], "x"),
                        false => propose(&[(REAL_PPT, value)]),
                    };
                    let test = format!(r#"{{"kind":"cpu_all_core_heavy","minutes":{}}}"#, 5 + odd);
                    revising(
                        &answer,
                        &plan_with(ctx.goal, ctx.test_mode, &[REAL_PPT], &test),
                    )
                })
                .await;
                let case = format!("{mode:?}, away {away}, marked {marked}: {asked}, {in_a_row}");
                assert!(in_a_row <= 2, "{case}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_answer_is_no_progress() {
    for mode in BOTH_MODES {
        let stopped = |s: &mut aituner_brain::Session| s.limit_trials_stopped = true;
        let (asked, _) = a_day(mode, REAL_PPT, false, stopped, |_, _| {
            decision_json(&[], &[(REAL_PPT, 900)], "x")
        })
        .await;
        assert!(asked <= 20, "{mode:?}: {asked}");
    }
}

/// Neither is a plan that differs only in what comes later.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_that_changes_nothing_now_is_no_progress_for_ever() {
    for mode in BOTH_MODES {
        for later in [false, true] {
            let (asked, _) = a_day(
                mode,
                REAL_PPT,
                false,
                |_| {},
                move |n, ctx| {
                    let odd = u32::try_from(n % 2).unwrap();
                    let mut plan = plan_with(ctx.goal, ctx.test_mode, &[REAL_PPT], ALL_CORE);
                    if later {
                        let mut second = plan.phases[0].clone();
                        second.id = "p2".into();
                        second.knobs = vec![id(REAL_BOOST)];
                        second.test.patterns[0].minutes = 1 + odd;
                        plan.phases.push(second);
                    } else {
                        plan.phases[0].consult.after_minutes = 5 + odd;
                    }
                    revising(&decision_json(&[], &[], "x"), &plan)
                },
            )
            .await;
            assert!(asked <= 25, "{mode:?}, later {later}: {asked}");
        }
    }
}
