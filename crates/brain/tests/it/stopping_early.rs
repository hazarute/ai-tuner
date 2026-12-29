//! A core is not finished where it is kept while the step below was tried and
//! never judged. The model is told once for each core.

use std::collections::BTreeSet;
use std::time::Duration;

use aituner_ai::{Purpose, RejectReason, TrialOutcome, TrialRecord};
use aituner_brain::{LoadDeaths, Session};
use aituner_schema::{Goal, KnobId, TestMode};

use crate::executor::{START_MS, consult_of, good_model};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::REAL_CO_CORES;

const NEVER: RejectReason = RejectReason::NeverJudged { at: -20 };

/// Cores that are kept at -15 on real hardware, with these values of theirs in
/// the history. The model finishes `each` of the open ones where it is kept in
/// every answer. The user stays at the computer.
async fn finishing(
    mode: TestMode,
    cores: u8,
    each: usize,
    tried: &[(i32, TrialOutcome)],
    edit: impl FnOnce(&mut Session),
) -> Scene {
    let env = RealEnv::new(EN, move |req| {
        if req.purpose != Purpose::Decision {
            return good_model(req);
        }
        let context = consult_of(req);
        let kept = context.knobs.iter().map(|k| (k.spec.id.as_str(), k.lkg));
        let open = |(name, _): &(&str, i32)| {
            let is = |ids: &[KnobId]| ids.iter().any(|i| i.as_str() == *name);
            is(&context.allowed_knobs) && !is(&context.done_knobs)
        };
        let marks: Vec<(&str, i32)> = kept.filter(open).take(each).collect();
        Ok(decision_json(&[], &marks, "enough"))
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let names: Vec<String> = (0..cores).map(co).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    for value in [-5, -10, -15] {
        let step: Vec<(&str, i32)> = names.iter().map(|n| (*n, value)).collect();
        keep_real_step(&hwd, &step).await;
    }
    let scene = Scene::on(env, hwd, mode, &names).await;
    let mut session = scene.env.session();
    edit(&mut session);
    scene.save(&session);
    for name in &names {
        record(&scene, name, tried);
    }
    scene
}

fn record(scene: &Scene, knob: &str, tried: &[(i32, TrialOutcome)]) {
    for (value, outcome) in tried {
        let row = TrialRecord {
            goal: Goal::HighestPerformance,
            knob: id(knob),
            value: *value,
            outcome: *outcome,
            at_unix_ms: START_MS,
            measured: None,
            loads: None,
        };
        scene.env.store().record_trial(&row).unwrap();
    }
}

/// How often the model was refused a core's end, by core, and all questions.
fn refusals(scene: &Scene) -> (Vec<usize>, usize) {
    let asked = scene.env.consults();
    let of = |n: u8| {
        let told = asked.iter().filter_map(|c| refused_as(c, &co(n), -15));
        told.filter(|r| *r == NEVER).count()
    };
    ((0..REAL_CO_CORES).map(of).collect(), asked.len())
}

/// Two days with the user at the computer.
async fn two_days(scene: &Scene) {
    let h = scene.spawn();
    pass_time(&h, Duration::from_secs(2 * 24 * 60 * 60)).await;
    h.close().await;
}

/// The same over two days of the user's work, where nothing was tried below.
async fn questions_without(cores: u8, each: usize) -> usize {
    let scene = finishing(TestMode::IdleOnly, cores, each, &[], |_| ()).await;
    two_days(&scene).await;
    let (told, asked) = refusals(&scene);
    assert_eq!(told.iter().sum::<usize>(), 0);
    assert!(scene.env.session().is_monitoring());
    asked
}

const CUT: &[(i32, TrialOutcome)] = &[
    (-15, TrialOutcome::Passed),
    (-20, TrialOutcome::Interrupted),
    (-20, TrialOutcome::Untested),
];

#[tokio::test]
async fn a_core_is_finished_above_a_step_never_judged_only_when_said_twice() {
    let scene = finishing(TestMode::IdleOnly, 1, 1, CUT, |_| ()).await;
    let h = scene.spawn();
    wait_for(|| scene.env.consults().len() >= 2).await;
    let asked = scene.env.consults();
    assert_eq!(refused_as(&asked[1], &co(0), -15), Some(NEVER));
    assert_eq!(asked[1].done_knobs, []);
    wait_for(|| scene.env.session().done_knobs == [id(&co(0))]).await;
    h.close().await;
    // It is not put on the hardware by it.
    assert_eq!(scene.lkg(&co(0)).await, -15);
}

#[tokio::test]
async fn it_costs_one_question_for_an_answer_and_one_for_a_core_at_most() {
    // All eight in one answer: one question more.
    let without = questions_without(REAL_CO_CORES, 8).await;
    let scene = finishing(TestMode::IdleOnly, REAL_CO_CORES, 8, CUT, |_| ()).await;
    two_days(&scene).await;
    assert_eq!(refusals(&scene), (vec![1; 8], without + 1));
    assert!(scene.env.session().is_monitoring());

    // One in each answer: each is refused once, and all are finished.
    let without = questions_without(REAL_CO_CORES, 1).await;
    let scene = finishing(TestMode::IdleOnly, REAL_CO_CORES, 1, CUT, |_| ()).await;
    two_days(&scene).await;
    let (told, asked) = refusals(&scene);
    assert_eq!(told, [1; 8]);
    assert!(asked <= without + 8, "{asked}, and {without} without");
    assert!(scene.env.session().is_monitoring());
}

#[tokio::test]
async fn the_second_answer_counts_after_a_restart_and_whatever_came_since() {
    let scene = finishing(TestMode::IdleOnly, 1, 1, CUT, |_| ()).await;
    let h = scene.spawn();
    wait_for(|| scene.env.consults().len() >= 2).await;
    h.close().await;
    // As if it had ended right after the refusal was stored.
    let mut session = scene.env.session();
    assert_eq!(session.finish_asked, [change(&co(0), -15)]);
    session.done_knobs.clear();
    session.phase_index = 0;
    session.pending_reasons = vec![aituner_ai::ConsultReason::Rejected];
    scene.save(&session);
    record(&scene, &co(0), &[(-18, TrialOutcome::Interrupted)]);
    let before = scene.env.consults().len();
    let h = scene.spawn();
    wait_for(|| scene.env.session().done_knobs == [id(&co(0))]).await;
    h.close().await;
    let told: Vec<_> = scene.env.consults()[before..]
        .iter()
        .filter_map(|c| refused_as(c, &co(0), -15))
        .collect();
    assert_eq!(told, []);
}

#[tokio::test]
async fn a_core_is_finished_at_once_where_there_is_nothing_left_to_judge() {
    use TrialOutcome::*;
    let nothing = |_: &mut Session| ();
    let held = |s: &mut Session| {
        s.load_deaths = vec![LoadDeaths {
            // With another core, as it was tried.
            changes: vec![change(&co(0), -20), change(&co(1), -20)],
            deaths: 3,
            held: true,
            ..LoadDeaths::default()
        }];
    };
    let idle = TestMode::IdleOnly;
    type Edit = fn(&mut Session);
    type Case<'a> = (&'a str, TestMode, &'a [(i32, TrialOutcome)], Edit);
    let cases: [Case; 7] = [
        ("never tried", idle, &[(-15, Passed)], nothing),
        (
            "judged",
            idle,
            &[(-20, Interrupted), (-20, Passed)],
            nothing,
        ),
        // Within the margin of a failure further down.
        ("barred", idle, &[(-20, Interrupted), (-22, Mce)], nothing),
        ("more than a step", idle, &[(-21, Interrupted)], nothing),
        (
            "not deeper",
            idle,
            &[(-15, Interrupted), (-14, Interrupted)],
            nothing,
        ),
        ("held", idle, CUT, held),
        // Only the idle test may move a core further on real hardware.
        ("in normal use", TestMode::NormalUse, CUT, nothing),
    ];
    for (name, mode, tried, edit) in cases {
        let scene = finishing(mode, 1, 1, tried, edit).await;
        let h = scene.spawn();
        wait_for(|| scene.env.session().done_knobs == [id(&co(0))]).await;
        h.close().await;
        let told: BTreeSet<usize> = refusals(&scene).0.into_iter().collect();
        assert_eq!(told, [0].into(), "{name}");
        assert_eq!(scene.env.session().finish_asked, [], "{name}");
    }
}
