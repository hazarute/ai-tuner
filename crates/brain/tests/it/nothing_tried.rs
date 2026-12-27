//! A consultation whose only result is that nothing was tried leads to
//! nothing, whatever kept it from being tried: the wait before the next one
//! grows as the pace says, in every phase and while monitoring. The simulated
//! clock runs a whole day.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aituner_ai::testing::FakeProvider;
use aituner_ai::{ConsultContext, ConsultReason, RejectReason, Rejected};
use aituner_brain::{Clock, IdleGate, Session, wait_minutes};
use aituner_platform::Activity;
use aituner_schema::{
    ConsultPace, CoreSelector, Goal, PatternKind, Phase, PlannedPattern, TestMode,
};

use crate::boost::{REAL_BOOST, set_highest_goal, settled};
use crate::executor::{C0, Parts, Rig, START_MS, decision};
use crate::support::{ExecHarness, FakeActivity, FakeAwake};
use crate::trial::{act, consulting, planned};
use crate::untested::{World, idle};
use crate::usage::MINUTE;

const C1: &str = "cpu.co.core1";
/// What the model asks for every time.
const ASKED: u32 = 30;
const DAY_MINUTES: u64 = 24 * 60;

/// The most consultations a day can hold when every one of them leads to
/// nothing: the waits the default pace allows one after the other, and the
/// quick repeats that a refusal may bring, three in a row at most.
fn pace_allows(minutes: u64, asked: u32) -> usize {
    let (mut at, mut idle, mut scheduled) = (0u64, 0u32, 0usize);
    loop {
        at += u64::from(wait_minutes(ConsultPace::default(), asked, idle));
        if at > minutes {
            break;
        }
        scheduled += 1;
        idle += 1;
    }
    scheduled + 3
}

/// A model that proposes, every time it is asked, `step` from what is kept
/// on each of `knobs`, and asks to be asked again in [`ASKED`] minutes.
fn stepping_down_on(knobs: &'static [&'static str], step: i32) -> FakeProvider {
    FakeProvider::responder(move |request| {
        if request.purpose == aituner_ai::Purpose::Plan {
            return crate::executor::good_model(request);
        }
        let context = crate::executor::consult_of(request);
        let actions: Vec<String> = knobs
            .iter()
            .filter_map(|knob| {
                let kept = context.knobs.iter().find(|k| k.spec.id.as_str() == *knob)?;
                let next = kept.lkg + step;
                (kept.effective_min..=kept.effective_max)
                    .contains(&next)
                    .then(|| crate::trial::set(knob, next))
            })
            .collect();
        Ok(decision(
            &format!("[{}]", actions.join(",")),
            &format!(r#","next_consult_minutes":{ASKED}"#),
        ))
    })
}

/// A phase over `knob` in idle-only mode whose only load is a light one on
/// core `core`.
fn phase_loading(id: &str, knob: &str, core: u32) -> Phase {
    let mut phase = planned(0, &[knob]).plan.unwrap().phases.remove(0);
    phase.id = id.into();
    phase.test.mode = TestMode::IdleOnly;
    phase.test.patterns = vec![PlannedPattern {
        kind: PatternKind::CpuSingleCoreLight,
        core: CoreSelector::One(core),
        minutes: 1,
        period_ms: None,
    }];
    phase
}

/// An idle-only session past its last phase, which is monitored: phase `co`
/// tunes and loads core 0, phase `co1` tunes and loads core 1.
fn monitoring_two_phases(seq: u64) -> Session {
    let mut session = planned(seq, &[C0, C1]);
    session.test_mode = TestMode::IdleOnly;
    session.next_consult_minutes = Some(ASKED);
    let plan = session.plan.as_mut().unwrap();
    plan.phases = vec![phase_loading("co", C0, 0), phase_loading("co1", C1, 1)];
    session.phase_index = 2;
    session.done_knobs = vec![C0.parse().unwrap(), C1.parse().unwrap()];
    session
}

/// `parts` with a user who is away for good, as idle-only mode needs.
fn away(mut parts: Parts) -> Parts {
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    parts.cfg.max_calls_per_day = u32::MAX;
    parts
}

/// Runs an executor of `parts` over what `rig` saved for a simulated day,
/// and gives back what the model was told.
async fn a_day(rig: &Rig, parts: Parts) -> Vec<ConsultContext> {
    let h: ExecHarness = rig.spawn(parts);
    let end = START_MS + DAY_MINUTES * MINUTE;
    let wait = async {
        while rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .unwrap();
    h.close().await;
    rig.consults()
}

fn told(consults: &[ConsultContext], wanted: fn(&RejectReason) -> bool) -> bool {
    consults.iter().any(|c| {
        c.rejections
            .iter()
            .any(|r| matches!(r, Rejected::Action { reason, .. } if wanted(reason)))
    })
}

#[tokio::test]
async fn values_of_two_phases_proposed_while_monitoring_do_not_make_the_model_ask_for_ever() {
    // Monitoring in idle-only mode. Each phase loads its own core; the model
    // proposes a value for both cores together every time it is asked, and
    // asks to be asked again in half an hour. Core 1, of the phase the trial
    // runs, is tried on its own load and core 0 refused, until core 1 is at
    // its limit and core 0 is proposed alone. Only a judged trial earns a
    // consultation beyond what the pace allows.
    let mut w = World::new(stepping_down_on(&[C0, C1], -5), monitoring_two_phases).await;
    let parts = away(w.parts(Some(idle())));
    let consults = a_day(&w.rig, parts).await;
    let allowed = pace_allows(DAY_MINUTES, ASKED);
    let judged = w.outcomes().len();
    eprintln!(
        "idle_only, monitoring, values of two phases, 24 h: {} consultations \
         (the pace allows {allowed} besides one for each of {judged} judged trials), \
         {} loads run",
        consults.len(),
        w.bench.runs(true).len()
    );
    assert!(
        consults.len() <= allowed + judged,
        "{} > {allowed} + {judged}",
        consults.len()
    );
    // The model is told the reason it can act on, never that its plan does
    // not load a core that one of its phases does load.
    assert!(!told(&consults, |r| *r == RejectReason::NoLoadOnCore));
    assert!(told(&consults, |r| *r == RejectReason::AnotherPhase));
}

#[tokio::test]
async fn a_value_refused_before_the_apply_does_not_make_the_model_ask_for_ever() {
    // What looks like real hardware, under highest_performance in idle-only
    // mode. The phase was saved without a single-core light load: a boost raise
    // passes the decision and is refused just before it would be applied.
    let (rig, hwd) = Rig::new(stepping_down_on(&[REAL_BOOST], 25)).await;
    let seq = set_highest_goal(&hwd).await;
    let mut session = planned(seq, &[REAL_BOOST]);
    session.goal = Goal::HighestPerformance;
    session.test_mode = TestMode::IdleOnly;
    session.next_consult_minutes = Some(ASKED);
    let plan = session.plan.as_mut().unwrap();
    plan.goal = Goal::HighestPerformance;
    plan.phases[0].test.mode = TestMode::IdleOnly;
    rig.store().save_session(&session).unwrap();
    let client = settled(&hwd);
    client.pretend_real_hardware();
    client.pretend_ryzen_boost();
    let mut parts = away(rig.parts(&hwd));
    parts.hwd = client.clone();
    let consults = a_day(&rig, parts).await;

    let allowed = pace_allows(DAY_MINUTES, ASKED);
    eprintln!(
        "idle_only, a boost raise refused before the apply, 24 h: {} consultations \
         (the pace allows {allowed}), {} applies",
        consults.len(),
        client.count("apply_candidate")
    );
    assert!(told(&consults, |r| *r == RejectReason::BoostNeedsTestLoad));
    assert_eq!(client.count("apply_candidate"), 0);
    assert!(consults.len() <= allowed, "{} > {allowed}", consults.len());
}

#[tokio::test]
async fn a_trial_put_off_for_want_of_use_leaves_the_consultation_idle() {
    // Normal use on a computer nobody uses. The scheduled consultation, the
    // third in a row, makes a trial; the trial is put off untested. The
    // consultation led to nothing: the next wait is longer still.
    let mut w = World::new(consulting(vec![act(-5)]), |seq| Session {
        pending_reasons: vec![ConsultReason::Scheduled],
        idle_consults: 2,
        ..planned(seq, &[C0])
    })
    .await;
    let h = w.spawn(Some(idle()));
    let session = w.until_saved(&h, |s| s.deferred_trial.is_some()).await;
    h.close().await;
    assert_eq!(w.rig.consults().len(), 1);
    assert_eq!(session.idle_consults, 3);
}

#[tokio::test]
async fn a_value_refused_for_a_core_the_layout_lacks_leaves_the_consultation_idle() {
    // Normal use with a use source. The scheduled consultation, the third in a
    // row, proposes core 3, which the brain's layout of the processor lacks:
    // it is refused at the decision with CannotLoadCore, no load runs, nothing
    // is recorded, and the consultation stays idle.
    const C3: &str = "cpu.co.core3";
    let model = consulting(vec![
        Ok(decision(
            &format!("[{}]", crate::trial::set(C3, -5)),
            &format!(r#","next_consult_minutes":{ASKED}"#),
        )),
        Ok(decision(
            "[]",
            &format!(r#","next_consult_minutes":{ASKED}"#),
        )),
    ]);
    let mut w = World::new(model, |seq| {
        let mut session = Session {
            pending_reasons: vec![ConsultReason::Scheduled],
            idle_consults: 2,
            ..planned(seq, &[C3])
        };
        session.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::One(0),
            minutes: 1,
            period_ms: None,
        }];
        session
    })
    .await;
    let mut parts = w.parts(Some(idle()));
    parts.cores = crate::executor::cores()[..3].to_vec();
    let h = w.rig.spawn(parts);
    until_asked(&w, &h, 2).await;
    h.close().await;

    assert_eq!(w.rig.consults()[1].reasons, [ConsultReason::Rejected]);
    assert_eq!(
        w.rig.consults()[1].rejections,
        [Rejected::Action {
            knob: C3.parse().unwrap(),
            value: -5,
            reason: RejectReason::CannotLoadCore,
        }]
    );
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(w.hardware(C3).await, (0, false));
    assert!(w.outcomes().is_empty());
    assert_eq!(w.rig.session().idle_consults, 3);
}

#[tokio::test]
async fn an_idle_test_that_was_cut_short_leaves_the_consultation_idle() {
    let mut answers = vec![act(-5)];
    answers.extend((0..60).map(|_| {
        Ok(decision(
            "[]",
            &format!(r#","next_consult_minutes":{ASKED}"#),
        ))
    }));
    let mut w = World::new(consulting(answers), |seq| Session {
        pending_reasons: vec![ConsultReason::Scheduled],
        idle_consults: 2,
        ..planned(seq, &[C0])
    })
    .await;
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    let mut parts = w.parts(Some(idle()));
    parts.gate = Some(IdleGate::new(user.clone(), Arc::new(FakeAwake::default())));
    w.bench.hold_loads.store(true, Ordering::SeqCst);
    let h = w.rig.spawn(parts);

    let bench = w.bench.clone();
    let clock = w.rig.clock.clone();
    let helper = tokio::spawn(async move {
        let mut seen = 0;
        loop {
            let now = bench.runs(true).len();
            if now > seen {
                seen = now;
                user.set(Activity::Active);
                let back = clock.now_unix_ms() + 60 * MINUTE;
                while clock.now_unix_ms() < back {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                user.set(Activity::Idle { since_unix_ms: 1 });
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    let end = START_MS + DAY_MINUTES * MINUTE;
    let day = async {
        while w.rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), day)
        .await
        .expect("a simulated day");
    helper.abort();

    let consults = w.rig.consults();
    let allowed = pace_allows(DAY_MINUTES, ASKED);
    assert!(consults.len() <= allowed, "{} > {allowed}", consults.len());
    let outcomes = outcomes_of(&w.rig);
    assert!(
        outcomes
            .iter()
            .all(|o| *o == aituner_ai::TrialOutcome::Untested),
        "{outcomes:?}"
    );
    assert!(w.rig.session().idle_consults >= 3);
    h.close().await;
}

#[tokio::test]
async fn a_value_for_a_core_the_layout_lacks_is_refused_in_normal_use_too() {
    const C3: &str = "cpu.co.core3";
    let model = || {
        consulting(vec![Ok(decision(
            &format!("[{}]", crate::trial::set(C3, -5)),
            "",
        ))])
    };
    let make_session = |seq| {
        let mut session = Session {
            pending_reasons: vec![ConsultReason::Scheduled],
            ..planned(seq, &[C3])
        };
        session.plan.as_mut().unwrap().phases[0].test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::One(0),
            minutes: 1,
            period_ms: None,
        }];
        session
    };

    // With a use source in normal use: refused with CannotLoadCore.
    let mut w = World::new(model(), make_session).await;
    let mut parts = w.parts(Some(idle()));
    parts.cores = crate::executor::cores()[..3].to_vec();
    let h = w.rig.spawn(parts);
    until_asked(&w, &h, 2).await;
    h.close().await;

    assert!(records(&w).is_empty(), "{:?}", records(&w));
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(
        w.rig.consults()[1].rejections,
        [Rejected::Action {
            knob: C3.parse().unwrap(),
            value: -5,
            reason: RejectReason::CannotLoadCore,
        }]
    );

    // Without a use source: tried as before, not refused.
    let mut w = World::new(model(), make_session).await;
    let mut parts = w.parts(None);
    parts.cores = crate::executor::cores()[..3].to_vec();
    let h = w.rig.spawn(parts);
    until_asked(&w, &h, 2).await;
    h.close().await;

    assert_eq!(
        records(&w),
        [(C3.to_owned(), -5, aituner_ai::TrialOutcome::Passed)]
    );
    assert!(w.rig.consults()[1].rejections.is_empty());
}

/// Both cores five steps down, once; the plan is finished after that.
fn both_down_once() -> FakeProvider {
    consulting(vec![Ok(decision(
        &format!(
            "[{},{}]",
            crate::trial::set(C0, -5),
            crate::trial::set(C1, -5)
        ),
        "",
    ))])
}

/// What was recorded, knob by knob.
fn records(w: &World) -> Vec<(String, i32, aituner_ai::TrialOutcome)> {
    let trials = w.rig.store().trials().unwrap();
    trials
        .iter()
        .map(|t| (t.knob.to_string(), t.value, t.outcome))
        .collect()
}

/// Waits until the model has been asked `n` times.
async fn until_asked(w: &World, h: &ExecHarness, n: usize) {
    let wait = async {
        while w.rig.consults().len() < n {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("the model is asked again");
}

#[tokio::test]
async fn while_monitoring_a_value_of_another_phase_is_refused_at_the_decision_and_the_rest_tried() {
    // Monitoring in idle-only mode; each phase loads its own core. A decision
    // over both cores is a trial of the last phase with one of its knobs,
    // `co1`: core 1 is tried on that phase's load, and core 0, of phase `co`,
    // is refused at once with a reason the model can act on.
    let mut w = World::new(both_down_once(), |seq| Session {
        pending_reasons: vec![ConsultReason::Scheduled],
        ..monitoring_two_phases(seq)
    })
    .await;
    let parts = away(w.parts(Some(idle())));
    let h = w.rig.spawn(parts);
    until_asked(&w, &h, 2).await;
    h.close().await;

    assert_eq!(
        records(&w),
        [(C1.to_owned(), -5, aituner_ai::TrialOutcome::Passed)]
    );
    let core1 = crate::executor::cores()[1].logical_cpus[0];
    assert!(w.bench.runs(true).iter().all(|r| r.cpu == Some(core1)));
    let second = &w.rig.consults()[1];
    assert_eq!(
        second.rejections,
        [Rejected::Action {
            knob: C0.parse().unwrap(),
            value: -5,
            reason: RejectReason::AnotherPhase,
        }]
    );
}

#[tokio::test]
async fn while_monitoring_a_saved_trial_over_two_phases_is_refused_before_the_apply_for_the_same_reason()
 {
    // A trial saved before the decision checked this: the check before the
    // apply is the same one, so it refuses the same value for the same
    // reason, and nothing is applied.
    let mut w = World::new(consulting(Vec::new()), |seq| Session {
        trial: crate::trial::with_trial(seq, &[(C0, -5), (C1, -5)]).trial,
        ..monitoring_two_phases(seq)
    })
    .await;
    let parts = away(w.parts(Some(idle())));
    let h = w.rig.spawn(parts);
    until_asked(&w, &h, 1).await;
    h.close().await;

    assert!(records(&w).is_empty(), "{:?}", records(&w));
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(
        w.rig.consults()[0].rejections,
        [Rejected::Action {
            knob: C0.parse().unwrap(),
            value: -5,
            reason: RejectReason::AnotherPhase,
        }]
    );
}

#[tokio::test]
async fn a_value_for_a_core_the_brain_cannot_load_is_refused_with_its_own_reason() {
    // Idle-only; the daemon offers core 3's curve optimizer, the brain's
    // layout of the processor has three cores. Each core is loaded in turn,
    // but no load can be put on core 3: no plan can change that, and the
    // model is told so.
    const C3: &str = "cpu.co.core3";
    let model = consulting(vec![Ok(decision(
        &format!("[{}]", crate::trial::set(C3, -5)),
        "",
    ))]);
    let mut w = World::new(model, |seq| {
        let mut session = Session {
            pending_reasons: vec![ConsultReason::Scheduled],
            ..planned(seq, &[C3])
        };
        session.test_mode = TestMode::IdleOnly;
        let phase = &mut session.plan.as_mut().unwrap().phases[0];
        phase.test.mode = TestMode::IdleOnly;
        phase.test.patterns = vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }];
        session
    })
    .await;
    let mut parts = away(w.parts(Some(idle())));
    parts.cores = crate::executor::cores()[..3].to_vec();
    let h = w.rig.spawn(parts);
    until_asked(&w, &h, 2).await;
    h.close().await;

    assert!(records(&w).is_empty(), "{:?}", records(&w));
    assert!(w.bench.runs(true).is_empty());
    assert_eq!(
        w.rig.consults()[1].rejections,
        [Rejected::Action {
            knob: C3.parse().unwrap(),
            value: -5,
            reason: RejectReason::CannotLoadCore,
        }]
    );
}

#[tokio::test]
async fn an_apply_the_daemon_never_answers_waits_and_asks_nobody() {
    // Idle-only, the model proposes a step every time it is asked. The
    // daemon never answers the apply: the brain waits and tries again, the
    // trial kept, and asks the model no more than the pace allows. Once the
    // daemon answers again the trial goes on.
    let (rig, hwd) = Rig::new(stepping_down_on(&[C0], -5)).await;
    let seq = crate::trial::goal_set(&hwd).await;
    let mut session = planned(seq, &[C0]);
    session.test_mode = TestMode::IdleOnly;
    session.next_consult_minutes = Some(ASKED);
    session.pending_reasons = vec![ConsultReason::Scheduled];
    session.plan.as_mut().unwrap().phases[0].test.mode = TestMode::IdleOnly;
    rig.store().save_session(&session).unwrap();
    let client = Arc::new(crate::support::CountingHwd::new(Arc::new(
        aituner_brain::SocketHwdClient::new(&hwd.socket),
    )));
    client.set_failing("apply_candidate", true);
    let mut parts = away(rig.parts(&hwd));
    parts.hwd = client.clone();
    let retry = parts.cfg.hwd_retry;
    let h: ExecHarness = rig.spawn(parts);
    let end = START_MS + DAY_MINUTES * MINUTE;
    let day = async {
        while rig.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), day)
        .await
        .unwrap();
    let asked = rig.consults().len();
    let tries = client.count("apply_candidate");
    let allowed = pace_allows(DAY_MINUTES, ASKED);
    let retries = usize::try_from(DAY_MINUTES * 60 / retry.as_secs().max(1)).unwrap() + 2;
    eprintln!(
        "idle_only, an apply the daemon never answers, 24 h: {asked} consultations \
         (the pace allows {allowed}), {tries} applies tried (at most {retries} with the waits)"
    );
    assert!(asked <= allowed, "{asked} > {allowed}");
    assert!(tries > 1 && tries <= retries, "{tries}");
    assert!(rig.session().trial.is_some());

    client.set_failing("apply_candidate", false);
    let wait = async {
        while !outcomes_of(&rig).contains(&aituner_ai::TrialOutcome::Passed) {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("the trial goes on once the daemon answers");
    h.close().await;
}

fn outcomes_of(rig: &Rig) -> Vec<aituner_ai::TrialOutcome> {
    rig.store()
        .trials()
        .unwrap()
        .iter()
        .map(|t| t.outcome)
        .collect()
}
