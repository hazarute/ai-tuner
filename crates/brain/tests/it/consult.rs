//! Consulting the model and scheduling the next consultation.

use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{AiError, ConsultReason, RejectReason, Rejected};
use aituner_brain::Session;
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::{Goal, Stage, TestMode, WaitReason};

use crate::executor::{
    C0, Parts, Rig, SETTLE, START, START_MS, change, decision, knob, plan_json, plan_over, until,
    until_planned, until_waiting,
};
use crate::support::ScriptedBench;
use crate::trial::{act, consulting, goal_set, planned, set};

#[tokio::test]
async fn rejection_reason_reaches_next_consult() {
    let (rig, hwd) = Rig::new(consulting(vec![act(-41)])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let next = rig.model.requests()[2].messages[1].content.clone();
    assert!(next.contains("out_of_safe_range"), "{next}");
    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(hwd.sim.value(&knob()), 0);
}

#[tokio::test]
async fn rejected_only_consults_capped() {
    let answers = vec![act(-41), act(-41), act(-41), act(-41)];
    let (rig, hwd) = Rig::new(consulting(answers)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let consults = rig.consults();
    let reasons: Vec<_> = consults.iter().take(4).map(|c| c.reasons.clone()).collect();
    assert_eq!(
        reasons,
        [
            vec![ConsultReason::PhaseStart],
            vec![ConsultReason::Rejected],
            vec![ConsultReason::Rejected],
            vec![ConsultReason::Scheduled],
        ]
    );
    assert!(consults[3].minutes_since_last_consult >= 30);
}

#[tokio::test]
async fn unreachable_provider_after_trial_waits_without_candidate() {
    let down = Err(AiError::Unreachable("down".into()));
    let (rig, hwd) = Rig::new(consulting(vec![act(-5), down])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::NoConnection).await;

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(rig.session().pending_reasons, [ConsultReason::TrialPassed]);
    until_planned(&mut h).await;
    assert_eq!(rig.consults()[2].reasons, [ConsultReason::TrialPassed]);
}

#[tokio::test]
async fn payment_required_is_provider_refused_until_start() {
    let refused = Err(AiError::Http {
        status: 402,
        body: "pay".into(),
    });
    let (rig, hwd) = Rig::new(consulting(vec![refused])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::ProviderRefused).await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(rig.consults().len(), 1);

    h.send(START).await;

    until_planned(&mut h).await;
    assert_eq!(rig.consults()[1].reasons, [ConsultReason::PhaseStart]);
}

#[tokio::test]
async fn budget_exhausted_stops_trials() {
    let (rig, hwd) = Rig::new(consulting(vec![act(-5), act(-10)])).await;
    let mut parts = rig.parts(&hwd);
    parts.cfg.monthly_budget_usd = Some(0.002);
    // Virtual time must not reach the next month, with its new budget.
    parts.cfg.budget_recheck = Duration::from_secs(1);
    let mut h = rig.spawn(parts);
    h.send(START).await;
    until_waiting(&mut h, WaitReason::BudgetExhausted).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!((rig.plans(), rig.consults().len()), (1, 1));
    assert_eq!(hwd.sim.value(&knob()), -5);
}

#[tokio::test]
async fn next_consult_minutes_schedules_wait() {
    let later = Ok(decision("[]", r#","next_consult_minutes":45"#));
    let (rig, hwd) = Rig::new(consulting(vec![later])).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_planned(&mut h).await;

    let next = &rig.consults()[1];
    assert_eq!(next.reasons, [ConsultReason::Scheduled]);
    assert_eq!(next.minutes_since_last_consult, 45);
    // In normal use the wait is watched, without a load.
    let runs = runs.lock().unwrap().clone();
    let watched = &runs[3];
    assert_eq!((watched.phase_id.as_str(), watched.load), ("co", false));
    assert_eq!(watched.duration, Duration::from_secs(45 * 60));
    assert_eq!(next.windows.len(), 1);
}

#[tokio::test]
async fn kernel_errors_during_a_wait_are_a_reason() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    rig.store().save_session(&planned(seq, &[C0])).unwrap();
    let mut bench = ScriptedBench::new(Vec::new());
    bench.push_errors_since(Ok(vec![KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: START_MS,
        line: "mce".into(),
        cpu: None,
    }]));
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_eq!(rig.consults()[0].reasons, [ConsultReason::ErrorEvent]);
    assert!(rig.session().last_check_ms >= START_MS + 30 * 60_000);
}

#[tokio::test]
async fn mark_done_at_lkg_completes_phase() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let session = rig.session();
    assert_eq!(
        (session.phase_index, session.done_knobs.clone()),
        (1, vec![knob()])
    );
    let consults = rig.consults();
    assert!(!consults[0].monitoring);
    assert_eq!(consults[0].allowed_knobs, [knob()]);
    let monitoring = &consults[1];
    assert!(monitoring.monitoring && monitoring.phase.is_none());
    assert_eq!(monitoring.reasons, [ConsultReason::PhaseStart]);
    assert!(monitoring.done_knobs.is_empty());
}

#[tokio::test]
async fn mark_done_new_value_tested_then_done() {
    let finish = Ok(decision(
        "[]",
        &format!(r#","mark_done":[{{"knob":"{C0}","final":-5}}]"#),
    ));
    let (rig, hwd) = Rig::new(consulting(vec![finish])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    assert_eq!(hwd.sim.value(&knob()), -5);
    let consults = rig.consults();
    assert_eq!(consults[1].reasons, [ConsultReason::TrialPassed]);
    assert_eq!(consults[1].done_knobs, [knob()]);
    assert_eq!(consults[2].reasons, [ConsultReason::PhaseStart]);
    assert!(consults[2].monitoring);
}

#[tokio::test]
async fn last_phase_done_enters_monitoring() {
    let (rig, hwd) = Rig::new(consulting(Vec::new())).await;
    let seq = goal_set(&hwd).await;
    let mut plan = plan_over(&[C0]);
    let mut second = plan.phases[0].clone();
    second.id = "next".into();
    second.knobs = vec!["cpu.co.core1".parse().unwrap()];
    plan.phases.push(second);
    let session = Session {
        plan: Some(plan),
        pending_reasons: vec![ConsultReason::PhaseStart],
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    let status = until_planned(&mut h).await;

    assert_eq!(status.phase_id, None);
    let consults = rig.consults();
    assert_eq!(consults[1].phase.as_ref().unwrap().id, "next");
    assert!(consults[2].monitoring);
    assert!(rig.session().is_monitoring());
}

/// A revision of the one-phase plan whose phase is called `id`.
fn renamed(id: &str) -> String {
    let mut plan = plan_over(&[C0]);
    plan.phases[0].id = id.into();
    serde_json::to_string(&plan).unwrap()
}

/// [`renamed`], with a phase that tests for longer: another piece of work.
fn reworked(id: &str) -> String {
    let mut plan: aituner_schema::Plan = serde_json::from_str(&renamed(id)).unwrap();
    plan.phases[0].test.patterns[0].minutes = 3;
    serde_json::to_string(&plan).unwrap()
}

#[tokio::test]
async fn a_revision_into_another_phase_announces_it() {
    let revise = Ok(decision(
        "[]",
        &format!(r#","plan_revision":{}"#, reworked("other")),
    ));
    let (rig, hwd) = Rig::new(consulting(vec![revise])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let next = &rig.consults()[1];
    assert_eq!(next.reasons, [ConsultReason::PhaseStart]);
    assert_eq!(next.phase.as_ref().unwrap().id, "other");
}

#[tokio::test]
async fn a_revision_that_only_renames_the_phase_is_not_a_new_phase() {
    let revise = Ok(decision(
        "[]",
        &format!(r#","plan_revision":{}"#, renamed("other")),
    ));
    let (rig, hwd) = Rig::new(consulting(vec![revise])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    // The new name is taken up, but the next consultation waits for its time.
    let next = &rig.consults()[1];
    assert_eq!(next.reasons, [ConsultReason::Scheduled]);
    assert!(next.minutes_since_last_consult >= 30);
    assert_eq!(next.phase.as_ref().unwrap().id, "other");
}

#[tokio::test]
async fn a_refusal_next_to_a_revision_of_the_same_phase_counts() {
    let revise = Ok(decision(
        &format!("[{}]", set(C0, -41)),
        &format!(r#","plan_revision":{}"#, renamed("co")),
    ));
    let (rig, hwd) = Rig::new(consulting(vec![revise])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    assert_eq!(rig.consults()[1].reasons, [ConsultReason::Rejected]);
}

#[tokio::test]
async fn invalid_plan_revision_reported() {
    let bad = plan_json(Goal::CoolQuiet, TestMode::IdleOnly, 30);
    let revise = Ok(decision("[]", &format!(r#","plan_revision":{bad}"#)));
    let (rig, hwd) = Rig::new(consulting(vec![revise])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let next = &rig.consults()[1];
    assert!(
        matches!(next.rejections[..], [Rejected::PlanRevision { .. }]),
        "{:?}",
        next.rejections
    );
    assert_eq!(
        rig.session().plan.unwrap().phases[0].test.mode,
        TestMode::NormalUse
    );
}

#[tokio::test]
async fn plan_revision_replaces_plan_and_keeps_done() {
    let mut revised = plan_over(&[C0]);
    let mut second = revised.phases[0].clone();
    second.id = "next".into();
    second.knobs = vec!["cpu.co.core1".parse().unwrap()];
    revised.phases.push(second);
    let revised = serde_json::to_string(&revised).unwrap();
    let revise = Ok(decision("[]", &format!(r#","plan_revision":{revised}"#)));
    let (rig, hwd) = Rig::new(consulting(vec![revise])).await;
    let seq = goal_set(&hwd).await;
    let session = Session {
        phase_index: 1,
        done_knobs: vec![knob()],
        pending_reasons: vec![ConsultReason::PhaseStart],
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    until(&mut h, |s| {
        s.stage == Stage::Monitoring && rig.consults().len() >= 2
    })
    .await;

    let after = &rig.consults()[1];
    assert_eq!(after.phase.as_ref().unwrap().id, "next");
    assert_eq!(after.done_knobs, [knob()]);
}

#[tokio::test]
async fn refused_knob_is_not_in_the_phase() {
    let other = Ok(decision(&format!("[{}]", set("cpu.co.core1", -5)), ""));
    let (rig, hwd) = Rig::new(consulting(vec![other])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    assert!(
        matches!(
            rig.consults()[1].rejections[..],
            [Rejected::Action {
                reason: RejectReason::NotInPhase,
                ..
            }]
        ),
        "{:?}",
        rig.consults()[1].rejections
    );
}

#[tokio::test]
async fn explanation_is_published() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(crate::executor::good_model)).await;
    goal_set(&hwd).await;
    hwd.hwd
        .lock()
        .await
        .apply_candidate(&change(-5), Instant::now())
        .unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;

    let status = until_planned(&mut h).await;

    assert_eq!(status.last_explain.as_deref(), Some("because"));
}
