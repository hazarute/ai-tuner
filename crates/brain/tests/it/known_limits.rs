//! A limit is not finished without being tried, and no value is tried again
//! that is known to be too slow.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{
    AiError, CompletionRequest, ConsultContext, ConsultReason, Purpose, RejectReason, Rejected,
    TrialOutcome,
};
use aituner_brain::{Clock, Command, LoadDeaths};
use aituner_schema::{Goal, KnobId, TestMode};
use aituner_stress::WORKLOAD_VERSION;

use crate::chains::overheat;
use crate::executor::{good_model, until};
use crate::killed::starts_with;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{
    ExecHarness, FAN, REAL_BOOST, REAL_EDC, REAL_PPT, REAL_TDC, REAL_TEMP, RealHwdOptions,
    RunFault, ppt_speed_pct,
};

const GOALS: [Goal; 3] = [
    Goal::CoolQuiet,
    Goal::CoolPerformance,
    Goal::HighestPerformance,
];

/// A user who is away from a computer that keeps `kept`, and a phase over
/// `knobs` under `goal` that `model` is about to be asked about.
async fn scene_of(
    goal: Goal,
    mode: TestMode,
    kept: &[(&str, i32)],
    knobs: &[&str],
    model: impl Fn(&CompletionRequest) -> Result<String, AiError> + Send + Sync + 'static,
) -> Scene {
    let env = RealEnv::new(EN, model);
    let hwd = setup_real_hwd(env.dir.path(), goal).await;
    for step in kept {
        keep_real_step(&hwd, &[*step]).await;
    }
    let scene = Scene::on(env, hwd, mode, knobs).await;
    let mut session = scene.env.session();
    session.goal = goal;
    session.plan.as_mut().unwrap().goal = goal;
    scene.save(&session);
    scene.away();
    scene
}

/// A lowered boost limit stays after a goal change like any other limit.
#[tokio::test]
async fn a_lowered_boost_limit_that_was_never_measured_is_not_finished() {
    let low = 4550;
    let goal = Goal::CoolPerformance;
    let mode = TestMode::NormalUse;
    let scene = scene_of(
        goal,
        mode,
        &[(REAL_BOOST, low)],
        &[REAL_BOOST],
        move |req| match req.purpose {
            Purpose::Decision => Ok(finish(REAL_BOOST, low)),
            _ => good_model(req),
        },
    )
    .await;
    let h = scene.spawn();
    wait_for(|| scene.env.consults().len() > 1).await;
    h.close().await;
    assert_eq!(scene.env.session().done_knobs, []);
    let told = &scene.env.consults()[1].rejections;
    let [Rejected::MarkDone { reason, .. }] = told.as_slice() else {
        panic!("{told:?}");
    };
    assert_eq!(*reason, RejectReason::NeverTried);
}

fn finish(knob: &str, value: i32) -> String {
    decision_json(&[], &[(knob, value)], "enough")
}

/// `answer` with a loss of `pct` accepted.
fn accepting(answer: String, pct: u32) -> String {
    answer.replace(
        r#""explain""#,
        &format!(r#""max_slowdown_pct":{pct},"explain""#),
    )
}

/// Runs until `n` consultations were made.
async fn asked(scene: &Scene, n: usize) -> ExecHarness {
    let h = scene.spawn();
    wait_for(|| scene.env.consults().len() >= n).await;
    h
}

fn is_done(scene: &Scene, knob: &str) -> bool {
    scene.env.session().done_knobs.contains(&id(knob))
}

/// How the values of `knob` were refused, in the order told.
fn refusals(scene: &Scene, knob: &str) -> Vec<(i32, RejectReason)> {
    let consults = scene.env.consults();
    let told = consults.iter().flat_map(|c| &c.rejections);
    told.filter_map(|r| match r {
        Rejected::Action {
            knob: k,
            value,
            reason,
        }
        | Rejected::MarkDone {
            knob: k,
            value,
            reason,
        } if *k == id(knob) => Some((*value, reason.clone())),
        _ => None,
    })
    .collect()
}

fn too_slow(slowdown_pct: i32, accepted_pct: u32) -> RejectReason {
    RejectReason::TooSlowForGoal {
        slowdown_pct,
        accepted_pct,
    }
}

fn known_slow(at: i32, slowdown_pct: i32, accepted_pct: u32) -> RejectReason {
    RejectReason::KnownTooSlow {
        at,
        slowdown_pct,
        accepted_pct,
    }
}

#[tokio::test]
async fn a_limit_is_not_finished_at_factory_without_being_tried() {
    for goal in GOALS {
        for mode in BOTH_MODES {
            let case = format!("{goal:?} {mode:?}");
            let answers = vec![
                finish(REAL_PPT, 1000),
                propose(&[(REAL_PPT, 65)]),
                finish(REAL_PPT, 1000),
            ];
            let scene = scene_of(goal, mode, &[], &[REAL_PPT], scripted(answers)).await;
            let h = scene.spawn();
            wait_for(|| is_done(&scene, REAL_PPT)).await;
            h.close().await;
            // That goal gains nothing from a lower limit.
            let expected = match goal {
                Goal::HighestPerformance => Vec::new(),
                _ => vec![(1000, RejectReason::NeverTried)],
            };
            assert_eq!(refusals(&scene, REAL_PPT), expected, "{case}");
            let tried = scene.outcomes(REAL_PPT, 65);
            assert_eq!(tried.len(), expected.len(), "{case}");
            // Asked again at once, as over any refusal.
            if goal != Goal::HighestPerformance {
                let reasons = &scene.env.consults()[1].reasons;
                assert_eq!(*reasons, [ConsultReason::Rejected], "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_kept_value_nothing_is_known_of_is_tried_itself_and_then_finished() {
    for goal in GOALS {
        for mode in BOTH_MODES {
            let case = format!("{goal:?} {mode:?}");
            let answers = vec![
                finish(REAL_PPT, 900),
                propose(&[(REAL_PPT, 900)]),
                finish(REAL_PPT, 900),
            ];
            let kept = [(REAL_PPT, 900)];
            let scene = scene_of(goal, mode, &kept, &[REAL_PPT], scripted(answers)).await;
            let h = scene.spawn();
            wait_for(|| is_done(&scene, REAL_PPT)).await;
            h.close().await;
            let told = refusals(&scene, REAL_PPT);
            assert_eq!(told, [(900, RejectReason::NeverTried)], "{case}");
            assert_eq!(scene.applies(), 1, "{case}");
            let trials = scene.env.trials();
            assert_eq!(trials.len(), 1, "{case}");
            assert_eq!(trials[0].outcome, TrialOutcome::Passed, "{case}");
            let measured = trials[0].measured.as_ref().unwrap();
            assert_eq!(measured.slowdown_pct, 3, "{case}");
            assert_eq!(scene.lkg(REAL_PPT).await, 900, "{case}");
        }
    }
}

/// The trial waits for the user to leave, over a restart of the brain, and a
/// lost answer to the promote does not end it without a verdict.
#[tokio::test]
async fn a_trial_of_the_kept_value_outlasts_a_restart_and_a_lost_answer() {
    // Asked in between, over the answer that was lost.
    let answers = vec![
        propose(&[(REAL_PPT, 900)]),
        decision_json(&[], &[], "wait"),
        finish(REAL_PPT, 900),
    ];
    let kept = [(REAL_PPT, 900)];
    let mode = TestMode::NormalUse;
    let model = scripted(answers);
    let scene = scene_of(Goal::CoolPerformance, mode, &kept, &[REAL_PPT], model).await;
    scene.back();
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    h.close().await;
    assert_eq!(scene.applies(), 0);
    scene.client.lose_next_reply("promote");
    scene.away();
    let h = scene.spawn();
    wait_for(|| is_done(&scene, REAL_PPT)).await;
    h.close().await;
    assert!(scene.passed(REAL_PPT, 900), "{:?}", scene.env.trials());
    assert_eq!(refusals(&scene, REAL_PPT), []);
}

/// One put off by an earlier version is taken up the same way.
#[tokio::test]
async fn a_saved_trial_of_the_kept_value_that_was_put_off_is_run() {
    let kept = [(REAL_PPT, 900)];
    let mode = TestMode::NormalUse;
    let model = scripted(Vec::new());
    let scene = scene_of(Goal::CoolPerformance, mode, &kept, &[REAL_PPT], model).await;
    let mut session = scene.env.session();
    session.pending_reasons.clear();
    let mut trial = saved_limit_trial();
    trial.base = [(id(REAL_PPT), 900)].into();
    session.deferred_trial = Some(trial);
    scene.save(&session);
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

#[tokio::test]
async fn a_kept_value_that_is_too_slow_is_not_finished() {
    for goal in GOALS {
        let answers = vec![
            propose(&[(REAL_PPT, 65)]),
            finish(REAL_PPT, 65),
            propose(&[(REAL_PPT, 1000)]),
            finish(REAL_PPT, 1000),
        ];
        let kept = [(REAL_PPT, 65)];
        let mode = TestMode::IdleOnly;
        let scene = scene_of(goal, mode, &kept, &[REAL_PPT], scripted(answers)).await;
        let h = scene.spawn();
        wait_for(|| is_done(&scene, REAL_PPT)).await;
        h.close().await;
        assert_eq!(
            refusals(&scene, REAL_PPT),
            [(65, too_slow(36, 3))],
            "{goal:?}"
        );
        assert_eq!(scene.applies(), 2, "{goal:?}");
        assert_eq!(scene.lkg(REAL_PPT).await, 1000, "{goal:?}");
    }
}

/// `cool_quiet` accepts what the decision says, or what the value was judged by.
#[tokio::test]
async fn cool_quiet_finishes_what_it_accepts() {
    for (asked, done) in [(None, true), (Some(36), true), (Some(20), false)] {
        let last = match asked {
            Some(pct) => accepting(finish(REAL_PPT, 65), pct),
            None => finish(REAL_PPT, 65),
        };
        let answers = vec![accepting(propose(&[(REAL_PPT, 65)]), 40), last];
        let mode = TestMode::IdleOnly;
        let model = scripted(answers);
        let scene = scene_of(Goal::CoolQuiet, mode, &[], &[REAL_PPT], model).await;
        let h = scene.spawn();
        wait_for(|| is_done(&scene, REAL_PPT) || !refusals(&scene, REAL_PPT).is_empty()).await;
        h.close().await;
        assert!(scene.passed(REAL_PPT, 65), "{asked:?}");
        let expected = match done {
            true => Vec::new(),
            false => vec![(65, too_slow(36, 20))],
        };
        assert_eq!(refusals(&scene, REAL_PPT), expected, "{asked:?}");
        assert_eq!(is_done(&scene, REAL_PPT), done, "{asked:?}");
    }
}

#[tokio::test]
async fn a_value_kept_for_a_quiet_computer_goes_back_in_one_trial_for_a_fast_one() {
    let answers = vec![
        accepting(propose(&[(REAL_PPT, 65)]), 40),
        finish(REAL_PPT, 65),
        finish(REAL_PPT, 65),
        propose(&[(REAL_PPT, 1000)]),
        finish(REAL_PPT, 1000),
    ];
    let mode = TestMode::IdleOnly;
    let model = scripted(answers);
    let scene = scene_of(Goal::CoolQuiet, mode, &[], &[REAL_PPT], model).await;
    let h = scene.spawn();
    wait_for(|| is_done(&scene, REAL_PPT)).await;
    h.send(Command::Start {
        goal: Goal::CoolPerformance,
        test_mode: mode,
    })
    .await;
    // The new plan asks for the same knob again.
    wait_for(|| scene.env.session().goal == Goal::CoolPerformance).await;
    h.close().await;
    let mut session = scene.env.session();
    assert!(session.done_knobs.is_empty());
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        mode,
        &[REAL_PPT],
        ALL_CORE,
    ));
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    let before = scene.applies();
    let h = scene.spawn();
    wait_for(|| is_done(&scene, REAL_PPT)).await;
    h.close().await;
    let told = refusals(&scene, REAL_PPT);
    assert_eq!(told, [(65, too_slow(36, 3))]);
    assert_eq!(scene.applies(), before + 1);
    assert_eq!(scene.lkg(REAL_PPT).await, 1000);
}

#[tokio::test]
async fn a_value_known_to_be_slow_is_refused_with_its_figures() {
    for goal in GOALS {
        let answers = vec![
            propose(&[(REAL_PPT, 65)]),
            propose(&[(REAL_PPT, 65)]),
            propose(&[(REAL_PPT, 45)]),
            finish(REAL_PPT, 50),
        ];
        let model = scripted(answers);
        let scene = scene_of(goal, TestMode::IdleOnly, &[], &[REAL_PPT], model).await;
        let h = asked(&scene, 5).await;
        h.close().await;
        let slow = known_slow(65, 36, 3);
        assert_eq!(
            refusals(&scene, REAL_PPT)[..3],
            [(65, slow.clone()), (45, slow.clone()), (50, slow)],
            "{goal:?}"
        );
        assert_eq!(scene.applies(), 1, "{goal:?}");
    }
}

/// Decided by a version that did not know better, or before a deeper
/// undervolt was taken back.
#[tokio::test]
async fn a_value_known_to_be_slow_is_refused_before_the_apply_too() {
    for kept in [None, Some((co(0), -5))] {
        let answers = vec![propose(&[(REAL_PPT, 65)])];
        let mode = TestMode::IdleOnly;
        let model = scripted(answers);
        let goal = Goal::CoolPerformance;
        let scene = scene_of(goal, mode, &[], &[REAL_PPT], model).await;
        let h = asked(&scene, 2).await;
        h.close().await;
        assert_eq!(scene.outcomes(REAL_PPT, 65), [TrialOutcome::TooSlow]);
        if let Some((core, value)) = &kept {
            keep_real_step(&scene.hwd, &[(core, *value)]).await;
        }
        let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
        session.goal = goal;
        session.plan.as_mut().unwrap().goal = goal;
        let mut trial = waiting_ppt_trial();
        trial.changes = vec![change(REAL_PPT, 60)];
        session.load_trial = Some(trial);
        scene.save(&session);
        let before = scene.applies();
        let h = scene.spawn();
        wait_for(|| scene.waiting().is_none() && scene.env.session().trial.is_none()).await;
        pass_time(&h, HOUR).await;
        h.close().await;
        if kept.is_some() {
            // A deeper undervolt may have made it fast enough.
            assert_eq!(scene.applies(), before + 1);
            assert_eq!(refusals(&scene, REAL_PPT), []);
        } else {
            assert_eq!(scene.applies(), before);
            let told = refusals(&scene, REAL_PPT);
            assert_eq!(told, [(60, known_slow(65, 36, 3))]);
        }
    }
}

#[tokio::test]
async fn a_slow_value_is_tried_again_after_a_deeper_undervolt_was_kept() {
    let again = propose(&[(REAL_PPT, 65)]);
    let core = co(0);
    let knobs = [REAL_PPT, core.as_str()];
    let answers = vec![again.clone(), again.clone()];
    let mode = TestMode::IdleOnly;
    let model = scripted(answers);
    let scene = scene_of(Goal::CoolPerformance, mode, &[], &knobs, model).await;
    let h = asked(&scene, 3).await;
    h.close().await;
    assert_eq!(refusals(&scene, REAL_PPT), [(65, known_slow(65, 36, 3))]);
    keep_real_step(&scene.hwd, &[(&core, -5)]).await;
    let mut session = scene.env.session();
    session.load_trial = None;
    session.last_event_seq = Some(scene.hwd.hwd.lock().await.status().last_event_seq);
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    // It is fast enough with that.
    scene.bench.never_slower();
    let scene = asking(scene, vec![again]);
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 65)).await;
    h.close().await;
    assert_eq!(scene.lkg(REAL_PPT).await, 65);
}

/// `scene` with a model that gives `answers` from now on.
fn asking(mut scene: Scene, answers: Vec<String>) -> Scene {
    let provider = RealEnv::new(EN, scripted(answers)).provider;
    scene.env.provider = provider;
    scene
}

/// The current limit costs the speed, so the power limit at factory is not
/// held up by it.
#[tokio::test]
async fn a_limit_at_factory_is_finished_while_another_costs_the_speed() {
    let answers = vec![
        propose(&[(REAL_TDC, 65)]),
        decision_json(&[], &[(REAL_PPT, 1000), (REAL_TDC, 65)], "enough"),
    ];
    let knobs = [REAL_PPT, REAL_TDC];
    let kept = [(REAL_TDC, 65)];
    let mode = TestMode::IdleOnly;
    let model = scripted(answers);
    let scene = scene_of(Goal::CoolPerformance, mode, &kept, &knobs, model).await;
    slowed_by_both(&scene);
    // The history of the power limit has a verdict.
    scene
        .env
        .store()
        .record_trial(&aituner_ai::TrialRecord {
            goal: Goal::CoolPerformance,
            knob: id(REAL_PPT),
            value: 60,
            outcome: TrialOutcome::Crashed,
            at_unix_ms: crate::executor::START_MS,
            measured: None,
            loads: None,
        })
        .unwrap();
    let h = scene.spawn();
    wait_for(|| is_done(&scene, REAL_PPT)).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert!(!is_done(&scene, REAL_TDC));
    let told = refusals(&scene, REAL_TDC);
    assert!(told.contains(&(65, too_slow(36, 3))), "{told:?}");
}

/// Next to a limit that costs too much every value of another one is slow. Its
/// refusal says so, and with the first one back at factory it is tried.
#[tokio::test]
async fn a_limit_is_tried_once_the_one_that_costs_the_speed_is_back() {
    let answers = vec![
        propose(&[(REAL_PPT, 65)]),
        finish(REAL_EDC, 1000),
        propose(&[(REAL_EDC, 900)]),
        propose(&[(REAL_PPT, 1000)]),
        propose(&[(REAL_EDC, 900)]),
        finish(REAL_EDC, 900),
    ];
    let knobs = [REAL_PPT, REAL_EDC];
    let kept = [(REAL_PPT, 65)];
    let mode = TestMode::IdleOnly;
    let model = scripted(answers);
    let scene = scene_of(Goal::CoolPerformance, mode, &kept, &knobs, model).await;
    let h = scene.spawn();
    wait_for(|| is_done(&scene, REAL_EDC)).await;
    h.close().await;
    assert_eq!(
        refusals(&scene, REAL_EDC),
        [
            (1000, RejectReason::NeverTried),
            (900, known_slow(1000, 36, 3))
        ]
    );
    assert_eq!(scene.outcomes(REAL_EDC, 900), [TrialOutcome::Passed]);
}

/// The lower of the power and the current limit costs speed.
fn slowed_by_both(scene: &Scene) {
    scene.bench.on_window(Box::new(|cpu, window| {
        if window.load {
            let lower = cpu.value_of(REAL_PPT).min(cpu.value_of(REAL_TDC));
            window.iterations_per_s = ppt_speed_pct(lower);
        }
    }));
}

#[tokio::test]
async fn nothing_is_asked_of_a_limit_while_limit_trials_are_stopped() {
    for kept in [900, 65] {
        let mode = TestMode::NormalUse;
        let keeps = [(REAL_PPT, kept)];
        let model = scripted(vec![finish(REAL_PPT, kept)]);
        let scene = scene_of(Goal::CoolPerformance, mode, &keeps, &[REAL_PPT], model).await;
        let mut session = scene.env.session();
        session.limit_trials_stopped = true;
        scene.save(&session);
        let h = scene.spawn();
        wait_for(|| is_done(&scene, REAL_PPT)).await;
        h.close().await;
        assert_eq!(refusals(&scene, REAL_PPT), []);
        assert!(scene.env.trials().is_empty());
    }
}

/// A plan has to keep the knob whose kept value is to be tried.
#[tokio::test]
async fn a_revision_keeps_the_knob_whose_kept_value_is_proposed() {
    for (known, taken_up) in [(false, false), (true, true)] {
        let plain = revision(TestMode::IdleOnly, &[REAL_TDC]);
        let new = plain.replace(
            r#""actions":[]"#,
            &format!(r#""actions":[{{"knob":"{REAL_PPT}","value":900}}]"#),
        );
        assert_ne!(new, plain);
        let first = match known {
            true => propose(&[(REAL_PPT, 900)]),
            false => decision_json(&[], &[], "wait"),
        };
        let knobs = [REAL_PPT, REAL_TDC];
        let mode = TestMode::IdleOnly;
        let kept = [(REAL_PPT, 900)];
        let model = scripted(vec![first, new]);
        let scene = scene_of(Goal::HighestPerformance, mode, &kept, &knobs, model).await;
        let h = asked(&scene, 3).await;
        h.close().await;
        let plan = scene.env.session().plan.unwrap();
        let has_ppt = plan.phases.iter().any(|p| p.knobs.contains(&id(REAL_PPT)));
        assert_eq!(has_ppt, !taken_up, "known: {known}");
    }
}

/// The last way out where no value can be tested: the plan goes on without the
/// knob, also while its trial waits and is taken back with it.
#[tokio::test]
async fn a_limit_whose_loads_end_the_program_can_be_left_out_of_the_plan() {
    for waits in [false, true] {
        let mode = TestMode::NormalUse;
        let plain = revision(mode, &[REAL_TDC]);
        let new = match waits {
            true => plain.replace(
                r#""actions":[]"#,
                &format!(r#""actions":[{{"knob":"{REAL_PPT}","value":1000}}]"#),
            ),
            false => plain.clone(),
        };
        assert_eq!(new != plain, waits);
        let answers = vec![propose(&[(REAL_PPT, 900)]), new];
        let knobs = [REAL_PPT, REAL_TDC];
        let model = scripted(match waits {
            true => answers[1..].to_vec(),
            false => answers,
        });
        let scene = scene_of(Goal::HighestPerformance, mode, &[], &knobs, model).await;
        scene.back();
        let mut session = scene.env.session();
        session.load_deaths = vec![LoadDeaths {
            changes: vec![change(REAL_PPT, 900)],
            deaths: 3,
            held: true,
            ..LoadDeaths::default()
        }];
        if waits {
            session.load_trial = Some(waiting_ppt_trial());
        }
        scene.save(&session);
        let h = scene.spawn();
        let left_out = |scene: &Scene| {
            let plan = scene.env.session().plan.unwrap();
            !plan.phases.iter().any(|p| p.knobs.contains(&id(REAL_PPT)))
        };
        wait_for(|| left_out(&scene)).await;
        h.close().await;
        assert_eq!(scene.waiting(), None, "waits: {waits}");
        let held = (900, RejectReason::LoadEndsProgram);
        assert_eq!(refusals(&scene, REAL_PPT).contains(&held), !waits);
        assert_eq!(scene.applies(), 0, "waits: {waits}");
    }
}

#[tokio::test]
async fn a_model_that_repeats_a_slow_value_causes_one_trial_and_paced_questions() {
    let repeats = |req: &CompletionRequest| match req.purpose {
        Purpose::Decision => Ok(propose(&[(REAL_PPT, 45)])),
        _ => good_model(req),
    };
    let waits = |req: &CompletionRequest| match req.purpose {
        Purpose::Decision => Ok(decision_json(&[], &[], "wait")),
        _ => good_model(req),
    };
    let mode = TestMode::IdleOnly;
    let goal = Goal::CoolPerformance;
    let mut made = Vec::new();
    for scene in [
        scene_of(goal, mode, &[], &[REAL_PPT], repeats).await,
        scene_of(goal, mode, &[], &[REAL_PPT], waits).await,
    ] {
        let h = scene.spawn();
        let from = h.clock.now_unix_ms();
        pass_time(&h, 24 * HOUR).await;
        h.close().await;
        let day = u64::try_from((24 * HOUR).as_millis()).unwrap();
        assert!(h_span(&scene, from) >= day);
        made.push((scene.applies(), scene.env.consults().len()));
        if scene.applies() > 0 {
            assert_eq!(scene.outcomes(REAL_PPT, 45), [TrialOutcome::TooSlow]);
        }
    }
    let [(tried, asked), (untried, idle)] = made[..] else {
        unreachable!()
    };
    assert_eq!((tried, untried), (1, 0));
    // The one over the verdict, the quick repeats of a refusal, and the pace
    // that begins anew after the verdict.
    assert!(
        asked <= idle + 6,
        "{asked} questions, {idle} without a value"
    );
}

/// The simulated time that passed since `from`.
fn h_span(scene: &Scene, from: u64) -> u64 {
    scene.env.clock.now_unix_ms() - from
}

// A model that knows nothing but what the refusals say.

/// The last refusal of `knob`, with the value.
fn refused(context: &ConsultContext, knob: &KnobId) -> Option<(i32, RejectReason)> {
    context.rejections.iter().rev().find_map(|r| match r {
        Rejected::Action {
            knob: k,
            value,
            reason,
        }
        | Rejected::MarkDone {
            knob: k,
            value,
            reason,
        } if k == knob => Some((*value, reason.clone())),
        _ => None,
    })
}

/// Works on one limit after the other: finishes it where it is kept, and does
/// what the refusal says where that is not accepted.
fn follows_the_refusals(req: &CompletionRequest) -> Result<String, AiError> {
    if req.purpose != Purpose::Decision {
        return good_model(req);
    }
    let context: ConsultContext = embedded(req);
    let open = |knob: &&KnobId| !context.done_knobs.contains(knob);
    let Some(knob) = context.allowed_knobs.iter().find(open) else {
        return Ok(decision_json(&[], &[], "nothing left"));
    };
    if !context.waiting_trial.is_empty() {
        return Ok(decision_json(&[], &[], "it waits"));
    }
    let state = context.knobs.iter().find(|k| &k.spec.id == knob).unwrap();
    let (factory, kept) = (state.factory, state.lkg);
    let nearer = |value: i32| match factory - value {
        left if left <= factory / 50 => factory,
        left => factory - left / 2,
    };
    let failed = context.history.iter().any(|t| {
        let failure = !matches!(t.outcome, TrialOutcome::Passed | TrialOutcome::Interrupted);
        &t.knob == knob && t.value == kept && failure
    });
    let value = match refused(&context, knob) {
        Some((_, RejectReason::NeverTried)) if kept < factory && failed => nearer(kept),
        Some((_, RejectReason::NeverTried)) if kept < factory => kept,
        Some((_, RejectReason::NeverTried)) => factory - (factory / 10).max(1),
        Some((
            value,
            RejectReason::TooSlowForGoal { .. }
            | RejectReason::KnownTooSlow { .. }
            | RejectReason::LoadEndsProgram,
        )) => nearer(value),
        _ => return Ok(finish(knob.as_str(), kept)),
    };
    // A value that overheated is no better the next time.
    let hot = |value: i32| {
        let mut its = context.history.iter();
        its.any(|t| &t.knob == knob && t.value == value && t.outcome == TrialOutcome::Thermal)
    };
    let mut value = value;
    while value > kept && value < factory && hot(value) {
        value = nearer(value);
    }
    if value == kept && value == factory {
        return Ok(finish(knob.as_str(), kept));
    }
    Ok(propose(&[(knob.as_str(), value)]))
}

/// A decision of [`follows_the_refusals`] that each time also asks for a plan
/// without the limit it is about.
fn leaves_out_what_it_works_on(req: &CompletionRequest) -> Result<String, AiError> {
    let answer = follows_the_refusals(req)?;
    if req.purpose != Purpose::Decision {
        return Ok(answer);
    }
    let context: ConsultContext = embedded(req);
    let open: Vec<&KnobId> = LIMITS
        .iter()
        .filter_map(|limit| context.knobs.iter().find(|k| k.spec.id == id(limit)))
        .map(|k| &k.spec.id)
        .filter(|k| !context.done_knobs.contains(k))
        .collect();
    let at_work = context.allowed_knobs.iter().find(|k| open.contains(k));
    let others = open.iter().filter(|k| Some(**k) != at_work);
    let others: Vec<&str> = others.map(|k| k.as_str()).collect();
    match others.is_empty() {
        true => Ok(answer),
        false => Ok(with_revision(
            answer,
            context.goal,
            context.test_mode,
            &others,
        )),
    }
}

/// `answer` that also revises the plan to one phase for each of `phases`.
fn with_revision(answer: String, goal: Goal, mode: TestMode, phases: &[&str]) -> String {
    let revised: serde_json::Value = serde_json::from_str(&revision(mode, phases)).unwrap();
    let mut plan = revised["plan_revision"].clone();
    plan["goal"] = serde_json::to_value(goal).unwrap();
    answer.replace(
        r#""explain""#,
        &format!(r#""plan_revision":{plan},"explain""#),
    )
}

/// What was said against revisions of the plan, in the order told.
fn refused_plans(scene: &Scene) -> Vec<String> {
    let consults = scene.env.consults();
    let told = consults.iter().flat_map(|c| &c.rejections);
    told.filter_map(|r| match r {
        Rejected::PlanRevision { issues } => Some(issues.join(" ")),
        _ => None,
    })
    .collect()
}

const LIMITS: [&str; 4] = [REAL_PPT, REAL_TDC, REAL_EDC, REAL_TEMP];

async fn until_all_are_done(scene: &Scene, case: &str) {
    let h = scene.spawn();
    let done = |scene: &Scene| LIMITS.iter().all(|knob| is_done(scene, knob));
    for _ in 0..72 {
        if done(scene) {
            break;
        }
        pass_time(&h, HOUR).await;
    }
    h.close().await;
    let last = scene.env.consults().last().map(|c| c.rejections.clone());
    assert!(
        done(scene),
        "{case}: {:?}, {last:?}, {:?}",
        scene.env.session().done_knobs,
        scene.env.trials()
    );
}

#[tokio::test]
async fn a_model_that_follows_the_refusals_finishes_every_limit() {
    let slow = [(REAL_PPT, 65), (REAL_TDC, 60), (REAL_TEMP, 90)];
    let untried: [(&str, i32); 0] = [];
    for goal in GOALS {
        for mode in BOTH_MODES {
            for kept in [&untried[..], &slow] {
                let case = format!("{goal:?} {mode:?} {kept:?}");
                let scene = scene_of(goal, mode, kept, &LIMITS, follows_the_refusals).await;
                slowed_by_both(&scene);
                until_all_are_done(&scene, &case).await;
                // Nothing that costs more than is accepted is left.
                let kept = [scene.lkg(REAL_PPT).await, scene.lkg(REAL_TDC).await];
                let speed = ppt_speed_pct(kept[0].min(kept[1]));
                assert!(speed >= 96.5, "{case}: {kept:?}");
            }
        }
    }
}

/// The trials that the refusals lead to are cut, or end the program.
#[tokio::test]
async fn a_model_that_follows_the_refusals_gets_past_trials_without_a_verdict() {
    let kept = [(REAL_PPT, 900), (REAL_TDC, 60)];
    for mode in BOTH_MODES {
        for held in [false, true] {
            let case = format!("{mode:?}, held: {held}");
            let goal = Goal::CoolPerformance;
            let scene = scene_of(goal, mode, &kept, &LIMITS, follows_the_refusals).await;
            slowed_by_both(&scene);
            if held {
                let mut session = scene.env.session();
                session.load_deaths = vec![LoadDeaths {
                    changes: vec![change(REAL_PPT, 900)],
                    deaths: 3,
                    held: true,
                    ..LoadDeaths::default()
                }];
                scene.save(&session);
            }
            let mut cuts = 0;
            scene.bench.on_fault(Box::new(move |_, run, _| {
                (!held && run.load && cuts < 3).then(|| {
                    cuts += 1;
                    RunFault::ReturnedAfter(Duration::from_secs(5))
                })
            }));
            until_all_are_done(&scene, &case).await;
            let kept = scene.lkg(REAL_PPT).await.min(scene.lkg(REAL_TDC).await);
            assert!(ppt_speed_pct(kept) >= 96.5, "{case}: {kept}");
            // The held value was given up for another one.
            assert_eq!(scene.passed(REAL_PPT, 900), !held, "{case}");
        }
    }
}

/// While monitoring every knob is finished: naming one again is no trial and
/// no refusal.
#[tokio::test]
async fn a_finished_limit_is_not_asked_for_a_trial_while_monitoring() {
    let answers = vec![finish(REAL_PPT, 900), propose(&[(REAL_PPT, 900)])];
    let kept = [(REAL_PPT, 900)];
    let mode = TestMode::IdleOnly;
    let model = scripted(answers);
    let scene = scene_of(Goal::CoolPerformance, mode, &kept, &[REAL_PPT], model).await;
    let mut session = scene.env.session();
    session.done_knobs = vec![id(REAL_PPT)];
    session.phase_index = 1;
    scene.save(&session);
    let h = asked(&scene, 2).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(refusals(&scene, REAL_PPT), []);
    assert_eq!(scene.applies(), 0);
}

/// What was measured with all knobs says nothing while some are not offered:
/// the kept values are measured again.
#[tokio::test]
async fn a_model_that_follows_the_refusals_finishes_while_knobs_are_not_offered() {
    let kept = [(REAL_PPT, 900)];
    let goal = Goal::CoolPerformance;
    let mode = TestMode::IdleOnly;
    let mut scene = scene_of(goal, mode, &kept, &LIMITS, follows_the_refusals).await;
    known_fast(&scene.env, &scene.hwd, &[900]).await;
    let opts = RealHwdOptions {
        hide_co: true,
        hide_boost: true,
        ..RealHwdOptions::default()
    };
    scene.hwd.hwd.lock().await.shutdown();
    scene = starts_with(scene, "boot-0", opts).await;
    scene.away();
    until_all_are_done(&scene, "hidden").await;
    assert!(scene.passed(REAL_PPT, 900));
}

/// A plan revision can drop the waiting trial of a limit. In the same answer
/// the limit is judged as one that waits no more.
#[tokio::test]
async fn a_limit_whose_waiting_trial_is_dropped_is_not_finished_untried() {
    let mode = TestMode::NormalUse;
    let plain = revision(mode, &[REAL_PPT]);
    let mark = format!(r#""mark_done":[{{"knob":"{REAL_PPT}","final":900}}]"#);
    let new = plain.replace(r#""mark_done":[]"#, &mark);
    assert_ne!(new, plain);
    let knobs = [REAL_PPT, REAL_TDC];
    let kept = [(REAL_PPT, 900)];
    let model = scripted(vec![new]);
    let scene = scene_of(Goal::HighestPerformance, mode, &kept, &knobs, model).await;
    scene.back();
    let mut session = scene.env.session();
    session.pending_reasons = vec![ConsultReason::ErrorEvent];
    let mut trial = waiting_ppt_trial();
    trial.changes = vec![change(REAL_PPT, 800), change(REAL_TDC, 900)];
    trial.base = [(id(REAL_PPT), 900), (id(REAL_TDC), 1000)].into();
    session.load_trial = Some(trial);
    scene.save(&session);
    scene.client.hide_knob(REAL_TDC);
    let h = asked(&scene, 2).await;
    h.close().await;
    assert_eq!(scene.waiting(), None);
    assert!(!is_done(&scene, REAL_PPT));
    let told = refusals(&scene, REAL_PPT);
    assert_eq!(told[0], (900, RejectReason::NeverTried), "{told:?}");
}

/// The computer overheats in each load that a candidate runs with a value of
/// `knob` that is `hot`. Counts them.
fn too_hot(
    scene: &Scene,
    knob: &str,
    hot: impl Fn(i32) -> bool + Send + Sync + 'static,
) -> Arc<Mutex<usize>> {
    let trips = Arc::new(Mutex::new(0));
    let (count, knob) = (trips.clone(), knob.to_owned());
    let (trip, hwd) = (overheat(scene), scene.hwd.hwd.clone());
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        let on = || hwd.try_lock().is_ok_and(|c| c.status().candidate_active);
        if run.load && hot(cpu.value_of(&knob)) && on() {
            *count.lock().unwrap() += 1;
            trip();
        }
        None
    }));
    trips
}

/// The trial of the kept value overheats each time, which is a verdict of the
/// value but no measurement: another value is the way out.
#[tokio::test]
async fn a_kept_value_that_overheats_in_its_trial_is_given_up_for_another() {
    let kept = [(REAL_PPT, 900)];
    for mode in BOTH_MODES {
        let goal = Goal::CoolPerformance;
        let scene = scene_of(goal, mode, &kept, &LIMITS, follows_the_refusals).await;
        too_hot(&scene, REAL_PPT, |ppt| ppt == 900);
        until_all_are_done(&scene, &format!("{mode:?}")).await;
        let outcomes = scene.outcomes(REAL_PPT, 900);
        assert!(outcomes.contains(&TrialOutcome::Thermal), "{outcomes:?}");
        assert!(outcomes.len() <= 2, "{mode:?}: {outcomes:?}");
    }
}

/// Where the computer cannot tell that the user is away, only the user can
/// have the trial run that a limit needs. Until then nothing is repeated. (In
/// idle-only mode the brain does not begin there.)
#[tokio::test]
async fn without_an_idle_gate_a_limit_is_finished_once_the_user_asks_for_the_test() {
    let mode = TestMode::NormalUse;
    let answers = vec![finish(REAL_PPT, 1000), propose(&[(REAL_PPT, 900)])];
    let answers = [answers, vec![finish(REAL_PPT, 900)]].concat();
    let model = scripted(answers);
    let goal = Goal::CoolPerformance;
    let mut scene = scene_of(goal, mode, &[], &[REAL_PPT], model).await;
    scene.gate = false;
    let mut h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    pass_time(&h, 24 * HOUR).await;
    assert_eq!(scene.env.consults().len(), 2);
    assert_eq!(scene.applies(), 0);
    let status = until(&mut h, |s| s.limit_trial_wait.is_some()).await;
    let note = status.limit_trial_wait.unwrap();
    assert!(note.contains("only \"test now\""), "{note}");
    h.send(Command::TestNow).await;
    wait_for(|| is_done(&scene, REAL_PPT)).await;
    h.close().await;
    assert!(scene.passed(REAL_PPT, 900));
}

/// 850 W cost 3.46 percent. That is more than 3 wherever it is judged, and
/// every figure says so.
#[tokio::test]
async fn a_loss_just_over_what_is_accepted_is_too_much_everywhere() {
    let again = [propose(&[(REAL_PPT, 850)]), propose(&[(REAL_PPT, 850)])];
    let finishes = [propose(&[(REAL_PPT, 850)]), finish(REAL_PPT, 850)];
    let kept = [(REAL_PPT, 850)];
    for (keeps, answers, outcome, told) in [
        (&[][..], again, TrialOutcome::TooSlow, known_slow(850, 4, 3)),
        (&kept, finishes, TrialOutcome::Passed, too_slow(4, 3)),
    ] {
        let model = scripted(answers.to_vec());
        let mode = TestMode::IdleOnly;
        let scene = scene_of(Goal::CoolPerformance, mode, keeps, &[REAL_PPT], model).await;
        let h = asked(&scene, 3).await;
        h.close().await;
        assert_eq!(scene.outcomes(REAL_PPT, 850), [outcome]);
        assert_eq!(refusals(&scene, REAL_PPT)[..1], [(850, told)]);
        let history = &scene.env.consults()[2].history;
        let shown = history.iter().find_map(|t| t.measured.as_ref()).unwrap();
        assert_eq!((shown.slowdown_pct, shown.accepted_pct), (4, 3));
        assert!(!is_done(&scene, REAL_PPT));
    }
}

/// A `final` nearer to factory is kept as a step, and finishes the limit only
/// where what it costs is accepted.
#[tokio::test]
async fn a_step_toward_factory_that_is_still_too_slow_is_kept_and_not_finished() {
    let kept = [(REAL_PPT, 65)];
    for (goal, accepted) in GOALS
        .map(|goal| (goal, None))
        .into_iter()
        .chain([(Goal::CoolQuiet, Some(40))])
    {
        for mode in BOTH_MODES {
            let case = format!("{goal:?} {mode:?} {accepted:?}");
            let step = match accepted {
                Some(pct) => accepting(finish(REAL_PPT, 70), pct),
                None => finish(REAL_PPT, 70),
            };
            let answers = vec![step, finish(REAL_PPT, 1000)];
            let scene = scene_of(goal, mode, &kept, &[REAL_PPT], scripted(answers)).await;
            let h = asked(&scene, 2).await;
            assert!(scene.passed(REAL_PPT, 70), "{case}");
            let first = scene.env.consults()[1].clone();
            wait_for(|| is_done(&scene, REAL_PPT)).await;
            h.close().await;
            assert_eq!(first.reasons, [ConsultReason::TrialPassed], "{case}");
            let is_finished = accepted.is_some();
            assert_eq!(
                scene.lkg(REAL_PPT).await,
                if is_finished { 70 } else { 1000 },
                "{case}"
            );
            let told = match is_finished {
                true => vec![],
                false => vec![(70, too_slow(33, 3))],
            };
            assert_eq!(refusals(&scene, REAL_PPT), told, "{case}");
        }
    }
}

/// Every overheat is told at once, but the same values wait longer each time
/// before they are tried again, in any trial.
#[tokio::test]
async fn values_that_overheat_each_time_are_tried_less_and_less_often() {
    let core = co(2);
    let limit = [(REAL_PPT, 900)];
    let cases = [
        (REAL_PPT, 900, &limit[..]),
        (REAL_PPT, 800, &limit),
        (core.as_str(), -5, &[]),
    ];
    for (knob, value, kept) in cases {
        let case = format!("{knob} {value}");
        let named = knob.to_owned();
        let repeats = move |req: &CompletionRequest| match req.purpose {
            Purpose::Decision => Ok(propose(&[(&named, value)])),
            _ => good_model(req),
        };
        let mode = TestMode::IdleOnly;
        let scene = scene_of(Goal::CoolPerformance, mode, kept, &[knob], repeats).await;
        let trips = too_hot(&scene, knob, move |v| v == value);
        let h = scene.spawn();
        pass_time(&h, 24 * HOUR).await;
        h.close().await;
        let trips = *trips.lock().unwrap();
        assert!((8..=20).contains(&trips), "{case}: {trips} in a day");
        let consults = scene.env.consults();
        let told = |c: &&ConsultContext| c.reasons.contains(&ConsultReason::Thermal);
        assert_eq!(consults.iter().filter(told).count(), trips, "{case}");
        let outcomes = scene.outcomes(knob, value);
        assert_eq!(outcomes, vec![TrialOutcome::Thermal; trips], "{case}");
        assert!(!scene.env.session().limit_trials_stopped, "{case}");
    }
}

/// The status says that it was the heat, and a request to test now ends the
/// wait.
#[tokio::test]
async fn the_status_says_that_values_wait_because_of_the_heat() {
    use aituner_ai::Lang;
    let core = co(2);
    for (lang, says, not) in [
        (
            Lang::En,
            "exceeded the temperature limit",
            "although nothing failed",
        ),
        (
            Lang::Tr,
            "sıcaklık sınırı aşıl",
            "hiçbir şey başarısız olmadan",
        ),
    ] {
        for (knob, value) in [(REAL_PPT, 800), (core.as_str(), -5)] {
            let named = knob.to_owned();
            let repeats = move |req: &CompletionRequest| match req.purpose {
                Purpose::Decision => Ok(propose(&[(&named, value)])),
                _ => good_model(req),
            };
            let mode = TestMode::IdleOnly;
            let mut scene = scene_of(Goal::CoolPerformance, mode, &[], &[knob], repeats).await;
            scene.env.lang = lang;
            let trips = too_hot(&scene, knob, move |v| v == value);
            let h = scene.spawn();
            pass_time(&h, 5 * HOUR).await;
            let limit = knob == REAL_PPT;
            let status = h.status.borrow().clone();
            let said = match limit {
                true => status.limit_trial_wait,
                false => status.loads_held,
            };
            let said = said.unwrap_or_default();
            assert!(said.contains(says) && !said.contains(not), "{knob}: {said}");
            let before = *trips.lock().unwrap();
            let from = h.clock.now_unix_ms();
            h.send(Command::TestNow).await;
            wait_for(|| *trips.lock().unwrap() > before).await;
            let waited = h.clock.now_unix_ms() - from;
            assert!(waited < 1_800_000, "{knob}: {waited}");
            h.close().await;
        }
    }
}

/// The kept value is too slow and every higher one overheats, factory too. The
/// computer failing at factory stops limit trials, and it can be finished.
#[tokio::test]
async fn a_slow_limit_below_values_that_all_overheat_is_finished_in_the_end() {
    let kept = [(REAL_PPT, 65)];
    for goal in GOALS {
        for mode in BOTH_MODES {
            for stored in [true, false] {
                let case = format!("{goal:?} {mode:?}, reference stored: {stored}");
                let scene = scene_of(goal, mode, &kept, &[REAL_PPT], follows_the_refusals).await;
                if !stored {
                    let mut session = scene.env.session();
                    session.speed.reference = None;
                    scene.save(&session);
                }
                too_hot(&scene, REAL_PPT, |ppt| ppt > 65);
                let h = scene.spawn();
                pass_time(&h, 24 * HOUR).await;
                h.close().await;
                assert!(
                    is_done(&scene, REAL_PPT),
                    "{case}: {:?}",
                    scene.env.trials()
                );
                assert!(scene.env.session().limit_trials_stopped, "{case}");
                assert!(scene.applies() <= 8, "{case}: {}", scene.applies());
                assert_eq!(scene.lkg(REAL_PPT).await, 65, "{case}");
            }
        }
    }
}

/// Leaving a limit out of the plan finishes it as `mark_done` would: the one is
/// accepted where the other is. Its phase may be moved.
#[tokio::test]
async fn a_revision_leaves_no_limit_out_that_may_not_be_finished() {
    let kept = [(REAL_PPT, 65)];
    for goal in GOALS {
        for mode in BOTH_MODES {
            let case = format!("{goal:?} {mode:?}");
            let wait = || decision_json(&[], &[], "revise");
            let answers = vec![
                with_revision(wait(), goal, mode, &[REAL_TDC]),
                with_revision(finish(REAL_PPT, 65), goal, mode, &[REAL_TDC]),
                with_revision(wait(), goal, mode, &[REAL_TDC, REAL_PPT]),
            ];
            let knobs = [REAL_PPT, REAL_TDC];
            let scene = scene_of(goal, mode, &kept, &knobs, scripted(answers)).await;
            known_loss(&scene, goal, 65, 36).await;
            let h = asked(&scene, 3).await;
            wait_for(|| phase_knobs(&scene) == [[id(REAL_TDC)], [id(REAL_PPT)]]).await;
            h.close().await;
            let told = refused_plans(&scene);
            assert_eq!(told.len(), 2, "{case}: {told:?}");
            for text in &told {
                for part in [
                    "cpu.ppt_w",
                    "kept at 65",
                    "36 percent",
                    "mark_done",
                    "phase",
                ] {
                    assert!(text.contains(part), "{case}, {part}: {text}");
                }
            }
            // As over any refusal, the model is asked again at once.
            let asked = scene.env.consults();
            assert_eq!(asked[1].reasons, [ConsultReason::Rejected], "{case}");
            assert!(!is_done(&scene, REAL_PPT), "{case}");
        }
    }
}

/// Has it on record that the kept limits with a power limit of `watts` cost
/// `loss` percent, by a trial under `goal`.
async fn known_loss(scene: &Scene, goal: Goal, watts: i32, loss: i32) {
    known_fast(&scene.env, &scene.hwd, &[watts]).await;
    let db = rusqlite::Connection::open(&scene.env.db).unwrap();
    let goal = serde_json::to_value(goal).unwrap();
    let outcome = if loss > 3 { "too_slow" } else { "passed" };
    let changed = db
        .execute(
            "UPDATE trials SET goal = ?1, outcome = ?2, \
             measured = json_set(measured, '$.slowdown_pct', ?3)",
            rusqlite::params![goal.as_str(), outcome, loss],
        )
        .unwrap();
    assert!(changed > 0);
}

/// Makes everything on record one of the loads of `version`.
fn made_with(scene: &Scene, version: u32) {
    let db = rusqlite::Connection::open(&scene.env.db).unwrap();
    let changed = db
        .execute("UPDATE trials SET workload_version = ?1", [version])
        .unwrap();
    assert!(changed > 0);
    let mut session = scene.env.session();
    session.workload_version = version;
    scene.save(&session);
}

/// What a limit costs depends on the load. What the loads of an earlier version
/// of the program lost neither bars a value nor goes to the model.
#[tokio::test]
async fn a_loss_under_other_loads_refuses_no_value() {
    let goal = Goal::CoolPerformance;
    for (version, refused) in [(1, false), (WORKLOAD_VERSION, true)] {
        let model = scripted(vec![propose(&[(REAL_PPT, 60)])]);
        let scene = scene_of(goal, TestMode::IdleOnly, &[], &[REAL_PPT], model).await;
        known_loss(&scene, goal, 65, 36).await;
        made_with(&scene, version);
        let h = scene.spawn();
        wait_for(|| {
            !refusals(&scene, REAL_PPT).is_empty() || !scene.outcomes(REAL_PPT, 60).is_empty()
        })
        .await;
        h.close().await;
        let expected = match refused {
            true => vec![(60, known_slow(65, 36, 3))],
            false => Vec::new(),
        };
        assert_eq!(refusals(&scene, REAL_PPT), expected, "{version}");
        let history = &scene.env.consults()[0].history;
        let told = history.iter().any(|t| t.measured.is_some());
        assert_eq!(told, refused, "{version}: {history:?}");
    }
}

/// Nor is a limit good enough because it was with those: it is tried itself.
#[tokio::test]
async fn a_limit_is_not_finished_over_a_loss_under_other_loads() {
    let goal = Goal::CoolPerformance;
    for (version, first) in [
        (1, vec![(900, RejectReason::NeverTried)]),
        (WORKLOAD_VERSION, Vec::new()),
    ] {
        let answers = vec![
            finish(REAL_PPT, 900),
            propose(&[(REAL_PPT, 900)]),
            finish(REAL_PPT, 900),
        ];
        let kept = [(REAL_PPT, 900)];
        let model = scripted(answers);
        let scene = scene_of(goal, TestMode::IdleOnly, &kept, &[REAL_PPT], model).await;
        known_loss(&scene, goal, 900, 2).await;
        made_with(&scene, version);
        let before = scene.outcomes(REAL_PPT, 900).len();
        let h = scene.spawn();
        wait_for(|| is_done(&scene, REAL_PPT)).await;
        h.close().await;
        assert_eq!(refusals(&scene, REAL_PPT), first, "{version}");
        let passed = scene.outcomes(REAL_PPT, 900);
        assert_eq!(passed.len(), before + first.len(), "{version}: {passed:?}");
    }
}

/// Nor is one finished at factory because a lower value was too slow with those.
#[tokio::test]
async fn a_limit_is_not_finished_at_factory_over_a_loss_under_other_loads() {
    let goal = Goal::CoolPerformance;
    for (version, first) in [
        (1, vec![(1000, RejectReason::NeverTried)]),
        (WORKLOAD_VERSION, Vec::new()),
    ] {
        let answers = vec![
            finish(REAL_PPT, 1000),
            propose(&[(REAL_PPT, 65)]),
            finish(REAL_PPT, 1000),
        ];
        let model = scripted(answers);
        let scene = scene_of(goal, TestMode::IdleOnly, &[], &[REAL_PPT], model).await;
        known_loss(&scene, goal, 65, 36).await;
        made_with(&scene, version);
        let h = scene.spawn();
        wait_for(|| is_done(&scene, REAL_PPT)).await;
        h.close().await;
        assert_eq!(refusals(&scene, REAL_PPT), first, "{version}");
    }
}

/// The ways out: what may be finished, what is not offered, what cannot be
/// tried.
#[tokio::test]
async fn a_revision_leaves_out_a_limit_that_may_be_finished_or_cannot_be_tried() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum How {
        Fast,
        AtFactory(Goal),
        Stopped,
        Gone,
        /// The values of its last trials.
        Unwritten(&'static [i32]),
        /// The settings, each with a value of another limit or none.
        EndsTheProgram(&'static [(i32, Option<i32>)]),
    }
    let performance = Goal::CoolPerformance;
    for (how, accepted) in [
        (How::Fast, true),
        (How::AtFactory(Goal::HighestPerformance), true),
        (How::AtFactory(Goal::CoolQuiet), false),
        (How::AtFactory(performance), false),
        (How::Stopped, true),
        (How::Gone, true),
        (How::Unwritten(&[800]), false),
        // The same value again says nothing of the others.
        (How::Unwritten(&[800, 800]), false),
        (How::Unwritten(&[800, 900]), true),
        (How::EndsTheProgram(&[(800, None)]), false),
        (How::EndsTheProgram(&[(800, None), (800, Some(900))]), false),
        (How::EndsTheProgram(&[(800, None), (900, None)]), true),
    ] {
        let case = format!("{how:?}");
        let mode = TestMode::IdleOnly;
        let (goal, kept) = match how {
            How::AtFactory(goal) => (goal, vec![]),
            How::Fast => (performance, vec![(REAL_PPT, 900)]),
            _ => (performance, vec![(REAL_PPT, 65)]),
        };
        let wait = decision_json(&[], &[], "revise");
        let answers = vec![with_revision(wait, goal, mode, &[REAL_TDC])];
        let knobs = [REAL_TDC, REAL_PPT];
        let mut scene = scene_of(goal, mode, &kept, &knobs, scripted(answers)).await;
        match how {
            How::Fast => known_loss(&scene, goal, 900, 3).await,
            How::AtFactory(_) => {}
            _ => known_loss(&scene, goal, 65, 36).await,
        }
        let mut session = scene.env.session();
        match how {
            How::Stopped => session.limit_trials_stopped = true,
            // Only errors are told while a knob is not offered.
            How::Gone => session.pending_reasons = vec![ConsultReason::ErrorEvent],
            How::EndsTheProgram(settings) => {
                let ended = |&(value, tdc): &(i32, Option<i32>)| LoadDeaths {
                    changes: std::iter::once(change(REAL_PPT, value))
                        .chain(tdc.map(|tdc| change(REAL_TDC, tdc)))
                        .collect(),
                    deaths: 3,
                    held: true,
                    ..LoadDeaths::default()
                };
                session.load_deaths = settings.iter().map(ended).collect();
            }
            How::Unwritten(values) => {
                for (n, &value) in values.iter().enumerate() {
                    let trial = aituner_ai::TrialRecord {
                        goal,
                        knob: id(REAL_PPT),
                        value,
                        outcome: TrialOutcome::Rejected,
                        at_unix_ms: crate::executor::START_MS + n as u64,
                        measured: None,
                        loads: None,
                    };
                    scene.env.store().record_trial(&trial).unwrap();
                }
            }
            _ => {}
        }
        scene.save(&session);
        if how == How::Gone {
            let opts = RealHwdOptions {
                hide_knob: Some(REAL_PPT.into()),
                ..RealHwdOptions::default()
            };
            scene.hwd.hwd.lock().await.shutdown();
            scene = starts_with(scene, "boot-0", opts).await;
            scene.away();
        }
        let h = asked(&scene, 1).await;
        wait_for(|| scene.env.session().pending_reasons.is_empty() || !accepted).await;
        if !accepted {
            wait_for(|| scene.env.consults().len() >= 2).await;
        }
        h.close().await;
        let left_out = phase_knobs(&scene) == [[id(REAL_TDC)]];
        assert_eq!(left_out, accepted, "{case}");
        assert_eq!(refused_plans(&scene).is_empty(), accepted, "{case}");
    }
}

/// A new plan, as after a change of the goal, has a phase for each limit whose
/// kept value may not be finished under it.
#[tokio::test]
async fn a_new_plan_leaves_no_kept_limit_out_that_may_not_be_finished() {
    for (kept, loss, demanded) in [(65, 36, true), (900, 3, false)] {
        for mode in BOTH_MODES {
            let case = format!("{kept} {mode:?}");
            let asked = Arc::new(Mutex::new(Vec::new()));
            let seen = asked.clone();
            let goal = Goal::CoolPerformance;
            let model = move |req: &CompletionRequest| {
                if req.purpose == Purpose::Decision {
                    return Ok(decision_json(&[], &[], "wait"));
                }
                let mut seen = seen.lock().unwrap();
                seen.push(req.messages.last().unwrap().content.clone());
                let knobs: &[&str] = if seen.len() == 1 {
                    &["cpu.co.core0"]
                } else {
                    &["cpu.co.core0", REAL_PPT]
                };
                Ok(serde_json::to_string(&plan_with(goal, mode, knobs, ALL_CORE)).unwrap())
            };
            let limit = [(REAL_PPT, kept)];
            // Decided under the goal before it.
            let scene = scene_of(Goal::CoolQuiet, mode, &limit, &[REAL_PPT], model).await;
            known_loss(&scene, goal, kept, loss).await;
            let h = scene.spawn();
            h.send(Command::Start {
                goal,
                test_mode: mode,
            })
            .await;
            let plan = |scene: &Scene| scene.env.session().plan.filter(|p| p.goal == goal);
            wait_for(|| plan(&scene).is_some()).await;
            h.close().await;
            let asked = asked.lock().unwrap();
            assert_eq!(
                asked.len(),
                if demanded { 2 } else { 1 },
                "{case}: {asked:?}"
            );
            if demanded {
                for part in ["cpu.ppt_w", "kept at 65", "36 percent", "phase"] {
                    assert!(asked[1].contains(part), "{case}, {part}: {}", asked[1]);
                }
            }
        }
    }
}

/// Also where it asks for plans without the limit it works on, and where the
/// values it is led to overheat.
#[tokio::test]
async fn a_model_that_follows_the_refusals_gets_past_heat_and_refused_plans() {
    type Model = fn(&CompletionRequest) -> Result<String, AiError>;
    let models: [(&str, Model); 2] = [
        ("follows", follows_the_refusals),
        ("leaves out", leaves_out_what_it_works_on),
    ];
    let slow = [(REAL_PPT, 65), (REAL_TDC, 60)];
    type IsHot = fn(i32) -> bool;
    let hot: [(&str, IsHot); 3] = [
        ("nothing", |_| false),
        ("some", |ppt| (500..700).contains(&ppt)),
        ("all", |ppt| ppt > 65),
    ];
    for goal in GOALS {
        for mode in BOTH_MODES {
            for (name, model) in models {
                for (which, is_hot) in hot {
                    let case = format!("{goal:?} {mode:?}, {name}, hot: {which}");
                    let scene = scene_of(goal, mode, &slow, &LIMITS, model).await;
                    slowed_by_both(&scene);
                    let trips = too_hot(&scene, REAL_PPT, is_hot);
                    until_all_are_done(&scene, &case).await;
                    let trips = *trips.lock().unwrap();
                    assert_eq!(trips > 0, which != "nothing", "{case}: {trips}");
                    assert_eq!(
                        scene.env.session().limit_trials_stopped,
                        which == "all",
                        "{case}"
                    );
                    let refused = refused_plans(&scene).len();
                    assert_eq!(refused > 0, name == "leaves out", "{case}: {refused}");
                    if which != "all" {
                        let kept = scene.lkg(REAL_PPT).await.min(scene.lkg(REAL_TDC).await);
                        assert!(ppt_speed_pct(kept) >= 96.5, "{case}: {kept}");
                    }
                }
            }
        }
    }
}

/// A revision that comes with another value of the limit: the limit keeps its
/// phase, wherever that is, and the value is tried.
#[tokio::test]
async fn a_revision_with_a_new_value_keeps_the_limit_until_it_is_tried() {
    for goal in GOALS {
        for mode in BOTH_MODES {
            for value in [900, 1000] {
                let case = format!("{goal:?} {mode:?} {value}");
                let new = || propose(&[(REAL_PPT, value)]);
                let answers = vec![
                    with_revision(new(), goal, mode, &[REAL_TDC]),
                    with_revision(new(), goal, mode, &[REAL_TDC, REAL_PPT]),
                ];
                let knobs = [REAL_PPT, REAL_TDC];
                let kept = [(REAL_PPT, 65)];
                let scene = scene_of(goal, mode, &kept, &knobs, scripted(answers)).await;
                known_loss(&scene, goal, 65, 36).await;
                scene.back();
                let h = asked(&scene, 1).await;
                wait_for(|| scene.waiting().is_some()).await;
                assert_eq!(
                    phase_knobs(&scene),
                    [[id(REAL_PPT), id(REAL_TDC)]],
                    "{case}"
                );
                scene.away();
                wait_for(|| scene.passed(REAL_PPT, value)).await;
                wait_for(|| phase_knobs(&scene) == [[id(REAL_TDC)], [id(REAL_PPT)]]).await;
                h.close().await;
                assert_eq!(refused_plans(&scene).len(), 1, "{case}");
                assert!(!is_done(&scene, REAL_PPT), "{case}");
            }
        }
    }
}

const LONG: &str = r#"{"kind":"cpu_all_core_heavy","minutes":3}"#;

/// Gives the plan of `scene` tests that are longer than the runs that measure
/// the speed, in which the computer overheats where `hot`. Counts the trips.
fn too_hot_in_long_runs(
    scene: &Scene,
    knobs: &[&str],
    hot: impl Fn(i32) -> bool + Send + Sync + 'static,
) -> Arc<Mutex<usize>> {
    let mut session = scene.env.session();
    session.plan = Some(plan_with(session.goal, scene.mode, knobs, LONG));
    scene.save(&session);
    let trips = Arc::new(Mutex::new(0));
    let count = trips.clone();
    let (trip, hwd) = (overheat(scene), scene.hwd.hwd.clone());
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        let on = || hwd.try_lock().is_ok_and(|c| c.status().candidate_active);
        let long = run.load && run.duration > Duration::from_secs(60);
        if long && hot(cpu.value_of(REAL_PPT)) && on() {
            *count.lock().unwrap() += 1;
            trip();
        }
        None
    }));
    trips
}

/// Tries the power limit in steps of 25 W, from the kept one on.
fn climbs(req: &CompletionRequest) -> Result<String, AiError> {
    if req.purpose != Purpose::Decision {
        return good_model(req);
    }
    let context: ConsultContext = embedded(req);
    if context.done_knobs.contains(&id(REAL_PPT)) || !context.waiting_trial.is_empty() {
        return Ok(decision_json(&[], &[], "wait"));
    }
    let hot = |value: i32| {
        let mut its = context.history.iter();
        its.any(|t| t.value == value && t.outcome == TrialOutcome::Thermal)
    };
    let next = (4..=40).map(|n| n * 25).find(|v| !hot(*v)).unwrap_or(1000);
    Ok(match refused(&context, &id(REAL_PPT)) {
        Some((_, RejectReason::TooSlowForGoal { .. })) => propose(&[(REAL_PPT, next)]),
        Some((_, RejectReason::NeverTried)) => propose(&[(REAL_PPT, 65)]),
        _ => finish(REAL_PPT, 65),
    })
}

/// Factory passes the short runs that measure the speed, and overheats in the
/// tests of the phase like everything above the kept value. The limits are
/// finished all the same, and the heat is paid for no longer.
async fn the_heat_of_long_tests_is_not_asked_about_for_ever(goal: Goal) {
    type Model = fn(&CompletionRequest) -> Result<String, AiError>;
    let models: [(&str, Model, &[&str], usize); 3] = [
        ("follows", follows_the_refusals, &LIMITS, 8),
        ("leaves out", leaves_out_what_it_works_on, &LIMITS, 8),
        // Each step of 25 W overheats up to factory.
        ("climbs", climbs, &[REAL_PPT], 38),
    ];
    for mode in BOTH_MODES {
        for (name, model, knobs, most_trips) in models {
            let case = format!("{goal:?} {mode:?}, {name}");
            let kept = [(REAL_PPT, 65)];
            let scene = scene_of(goal, mode, &kept, knobs, model).await;
            let trips = too_hot_in_long_runs(&scene, knobs, |ppt| ppt > 65);
            let h = scene.spawn();
            // Questions while there is something to try: monitoring has a
            // schedule of its own.
            let asked = || {
                let consults = scene.env.consults();
                consults.iter().filter(|c| !c.monitoring).count()
            };
            let mut seen = Vec::new();
            for _ in 0..3 {
                pass_time(&h, 24 * HOUR).await;
                seen.push((*trips.lock().unwrap(), asked()));
            }
            let status = h.status.borrow().clone();
            h.close().await;
            assert!(status.limit_trials_stopped, "{case}: {seen:?}");
            let said = status.last_explain.unwrap_or_default();
            assert!(
                said.contains("tried at their factory value"),
                "{case}: {said}"
            );
            for knob in knobs {
                assert!(is_done(&scene, knob), "{case}: {knob}");
            }
            assert_eq!(scene.lkg(REAL_PPT).await, 65, "{case}");
            assert!(seen[1].0 <= most_trips, "{case}: {seen:?}");
            assert_eq!(seen[1], seen[2], "{case}: {seen:?}");
            // One question for each trip, and as many for what comes of it.
            let (trips, asked) = seen[2];
            assert!(asked <= 2 * trips + 2 * knobs.len() + 4, "{case}: {seen:?}");
        }
    }
}

#[tokio::test]
async fn heat_in_long_tests_ends_the_trials_under_cool_quiet() {
    the_heat_of_long_tests_is_not_asked_about_for_ever(Goal::CoolQuiet).await;
}

#[tokio::test]
async fn heat_in_long_tests_ends_the_trials_under_cool_performance() {
    the_heat_of_long_tests_is_not_asked_about_for_ever(Goal::CoolPerformance).await;
}

#[tokio::test]
async fn heat_in_long_tests_ends_the_trials_under_highest_performance() {
    the_heat_of_long_tests_is_not_asked_about_for_ever(Goal::HighestPerformance).await;
}

/// A boost kept above factory has a phase of its own, so that the power limit
/// cannot be tried together with boost at factory. That is no dead end.
#[tokio::test]
async fn heat_in_long_tests_ends_the_trials_beside_a_kept_boost_raise() {
    for mode in BOTH_MODES {
        for boost_done in [true, false] {
            let case = format!("{mode:?}, boost finished: {boost_done}");
            let kept = [(REAL_BOOST, 5575), (REAL_PPT, 65)];
            let knobs = match boost_done {
                true => [REAL_BOOST, REAL_PPT],
                false => [REAL_PPT, REAL_BOOST],
            };
            let model = follows_the_refusals;
            let scene = scene_of(Goal::HighestPerformance, mode, &kept, &knobs, model).await;
            let trips = too_hot_in_long_runs(&scene, &knobs, |ppt| ppt > 65);
            let mut session = scene.env.session();
            let phases = &mut session.plan.as_mut().unwrap().phases;
            let mut second = phases[0].clone();
            phases[0].knobs = vec![id(knobs[0])];
            (second.id, second.knobs) = ("p2".into(), vec![id(knobs[1])]);
            phases.push(second);
            if boost_done {
                session.phase_index = 1;
                session.done_knobs = vec![id(REAL_BOOST)];
            }
            scene.save(&session);
            let h = scene.spawn();
            pass_time(&h, 48 * HOUR).await;
            let early = *trips.lock().unwrap();
            pass_time(&h, 24 * HOUR).await;
            h.close().await;
            assert!(scene.env.session().limit_trials_stopped, "{case}: {early}");
            assert!(is_done(&scene, REAL_PPT), "{case}");
            assert_eq!(*trips.lock().unwrap(), early, "{case}");
            // Nothing would find out any more that it is what fails.
            assert_eq!(scene.lkg(REAL_BOOST).await, 5550, "{case}");
        }
    }
}

/// What overheats with the limits at factory says that factory does, unless
/// something else that is set may be the cause.
#[tokio::test]
async fn an_overheat_at_factory_limits_counts_unless_something_else_may_cause_it() {
    let core = co(2);
    let core = core.as_str();
    let slow = (REAL_PPT, 65);
    let (tdc, tuned) = ((REAL_TDC, 60), (core, -5));
    let (raised, fan) = ((REAL_BOOST, 5575), (FAN, 120));
    let back = (REAL_PPT, 1000);
    for (kept, tried, counts) in [
        (vec![slow], vec![back], true),
        // What is kept lower only makes less heat, and so does an undervolt.
        (vec![slow, tdc], vec![back], true),
        (vec![slow, tuned], vec![back], true),
        (vec![slow], vec![(REAL_PPT, 900)], false),
        // The kept value itself.
        (vec![slow], vec![slow], false),
        (vec![slow, tdc], vec![back, (REAL_TDC, 900)], false),
        (vec![slow], vec![back, tuned], false),
        // Nor does a value that comes nearer to factory.
        (vec![slow, tuned, (core, -10)], vec![back, tuned], true),
        (
            vec![slow, tuned, (core, -10)],
            vec![back, (core, -15)],
            false,
        ),
        (vec![slow], vec![back, fan], false),
        (vec![slow, fan], vec![back], false),
        // Nor may a kept boost be put back with it where it has another phase.
        (vec![slow, raised], vec![back], true),
        (vec![slow, raised], vec![back, (REAL_BOOST, 5550)], true),
        (vec![slow], vec![back, raised], false),
    ] {
        let case = format!("{kept:?}, {tried:?}");
        let mode = TestMode::IdleOnly;
        let mut answers = vec![propose(&tried)];
        // The service has put a slow fan back to factory by then.
        let again = tried == [back] && kept.contains(&fan);
        answers.extend(again.then(|| propose(&[back])));
        let knobs = [REAL_PPT, REAL_TDC, REAL_BOOST, core, FAN];
        let scene = Scene::with_fan(mode, &knobs, answers).await;
        for step in &kept {
            keep_real_step(&scene.hwd, &[*step]).await;
        }
        let light = r#",{"kind":"cpu_single_core_light","minutes":1,"core":"all"}"#;
        let mut session = scene.session(&knobs, &format!("{LONG}{light}")).await;
        session.pending_reasons = vec![ConsultReason::PhaseStart];
        scene.save(&session);
        let trips = Arc::new(Mutex::new(0));
        let count = trips.clone();
        let (trip, hwd) = (overheat(&scene), scene.hwd.hwd.clone());
        scene.bench.on_fault(Box::new(move |_, run, _| {
            let on = || hwd.try_lock().is_ok_and(|c| c.status().candidate_active);
            if run.duration > Duration::from_secs(60) && on() {
                *count.lock().unwrap() += 1;
                trip();
            }
            None
        }));
        scene.away();
        let wanted = if again { 2 } else { 1 };
        let h = scene.spawn();
        wait_for(|| scene.outcomes(REAL_PPT, tried[0].1).len() >= wanted).await;
        h.close().await;
        assert_eq!(*trips.lock().unwrap(), wanted, "{case}");
        let failures = scene.env.session().speed.factory_failures;
        let expected = usize::from(counts) + usize::from(again);
        assert_eq!(failures, vec![TrialOutcome::Thermal; expected], "{case}");
        assert!(!scene.env.session().limit_trials_stopped, "{case}");
    }
}

/// The re-test of the kept values does not wait for values that wait out a
/// pause, and those are not lost over it.
#[tokio::test]
async fn a_due_retest_goes_before_values_that_wait_because_of_the_heat() {
    let core = co(2);
    for (knob, value) in [(REAL_TDC, 700), (core.as_str(), -5)] {
        for held in [false, true] {
            if held && knob != REAL_TDC {
                continue;
            }
            let case = format!("{knob}, held {held}");
            let scene = crate::chains::monitoring(&[(0, -5), (1, -5)], |session| {
                session.plan = Some(plan_with(
                    Goal::HighestPerformance,
                    TestMode::IdleOnly,
                    &[knob],
                    ALL_CORE,
                ));
                session.done_knobs = vec![id(knob)];
                session.co_recheck = true;
                let trial = aituner_brain::PendingTrial {
                    changes: vec![change(knob, value)],
                    limit_trial: knob == REAL_TDC,
                    base: [(id(knob), if knob == REAL_TDC { 1000 } else { 0 })].into(),
                    ..waiting_ppt_trial()
                };
                let slot = match knob == REAL_TDC {
                    true => &mut session.load_trial,
                    false => &mut session.trial,
                };
                *slot = Some(trial);
                session.slot_held = held;
                let mut tries = LoadDeaths {
                    changes: vec![change(knob, value)],
                    ..LoadDeaths::default()
                };
                // A pause of six hours.
                tries.repeats.times = 12;
                tries.repeats.since_ms = Some(crate::executor::START_MS);
                tries.repeats.hot = true;
                session.load_deaths = vec![tries];
            })
            .await;
            let h = scene.spawn();
            pass_time(&h, HOUR).await;
            assert!(crate::killed::retest_loads(&scene) > 0, "{case}");
            assert!(!scene.env.session().co_recheck, "{case}");
            assert_eq!(scene.outcomes(knob, value), [], "{case}");
            if held {
                h.send(Command::TestNow).await;
            }
            wait_for(|| scene.passed(knob, value)).await;
            h.close().await;
        }
    }
}

/// Another value that overheats each time has the speed at factory measured
/// once more, not once for each.
#[tokio::test]
async fn new_values_that_overheat_do_not_each_have_factory_measured_anew() {
    let next = Mutex::new(1000);
    let model = move |req: &CompletionRequest| {
        if req.purpose != Purpose::Decision {
            return good_model(req);
        }
        let context: ConsultContext = embedded(req);
        if !context.waiting_trial.is_empty() {
            return Ok(decision_json(&[], &[], "wait"));
        }
        let mut next = next.lock().unwrap();
        *next -= 5;
        Ok(propose(&[(REAL_PPT, *next)]))
    };
    let (goal, mode) = (Goal::CoolPerformance, TestMode::IdleOnly);
    let scene = scene_of(goal, mode, &[], &[REAL_PPT], model).await;
    let trips = too_hot_in_long_runs(&scene, &[REAL_PPT], |ppt| ppt < 1000);
    let h = scene.spawn();
    pass_time(&h, 24 * HOUR).await;
    h.close().await;
    let trips = *trips.lock().unwrap();
    assert!(trips >= 8, "{trips}");
    let runs = scene.bench.runs();
    let at_factory = runs
        .iter()
        .filter(|r| r.load && r.phase_id.is_empty())
        .count();
    assert_eq!(at_factory, 3, "{trips} trips");

    // After a start the next one has it measured again.
    let again = || scene.env.session().speed.remeasured_over_heat;
    assert!(again());
    let h = scene.spawn();
    let start = Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: mode,
    };
    h.send(start).await;
    wait_for(|| scene.env.session().goal == Goal::HighestPerformance).await;
    h.close().await;
    assert!(!again());
}
