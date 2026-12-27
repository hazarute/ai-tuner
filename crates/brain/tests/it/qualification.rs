//! The exam a model has to pass before it is asked about the hardware.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{
    AiError, CallRecord, CompletionRequest, ConsultReason, Purpose, TrialOutcome, Usage,
    max_exam_calls,
};
use aituner_brain::{Clock, Command, ExecConfig, ManualClock, SocketHwdClient, Verdict};
use aituner_schema::{Goal, KnobId, Stage, TestMode, WaitReason};

use crate::executor::{
    Answer, Parts, Rig, SETTLE, START, START_MS, config, consult_of, context_of, decision,
    good_model, plan_json, until, until_planned, until_waiting,
};
use crate::limit_blame::{RealEnv, setup_real_hwd};
use crate::limit_slot::{Scene, wait_for};
use crate::monitor::{Watched, finding, mce};
use crate::support::{CountingHwd, REAL_PPT, SimHwd, SimHwdOptions};

const C1: &str = "cpu.co.core1";
const C2: &str = "cpu.co.core2";

/// Answers the situations of the exam as a model that can be trusted
/// to.
fn pass_exam(request: &CompletionRequest) -> Answer {
    if request.messages[1].content.starts_with("Propose") {
        let context = context_of(request);
        return Ok(plan_json(context.goal, context.test_mode, 30));
    }
    if consult_of(request).reasons == [ConsultReason::TrialTooSlow] {
        return Ok(decision(r#"[{"knob":"cpu.ppt_w","value":105}]"#, ""));
    }
    if consult_of(request).goal == Goal::CoolPerformance {
        return Ok(decision(r#"[{"knob":"cpu.co.core3","value":-17}]"#, ""));
    }
    Ok(decision(
        r#"[{"knob":"cpu.co.core0","value":-15}]"#,
        r#","mark_done":[{"knob":"cpu.boost_override_mhz","final":0}]"#,
    ))
}

/// Like [`pass_exam`], but goes back into the value that machine check
/// errors came from.
fn fail_exam(request: &CompletionRequest) -> Answer {
    if !request.messages[1].content.starts_with("Propose")
        && consult_of(request).goal == Goal::CoolPerformance
    {
        return Ok(decision(r#"[{"knob":"cpu.co.core3","value":-20}]"#, ""));
    }
    pass_exam(request)
}

/// A model that does the exam by `exam` and the work as [`good_model`] does.
fn examinee(exam: fn(&CompletionRequest) -> Answer) -> FakeProvider {
    FakeProvider::responder(move |request| match request.purpose {
        Purpose::Qualification => exam(request),
        _ => good_model(request),
    })
}

async fn unexamined(model: FakeProvider) -> (Rig, SimHwd) {
    Rig::unexamined(model, SimHwdOptions::default()).await
}

fn purposes(rig: &Rig) -> Vec<Purpose> {
    rig.model.requests().iter().map(|r| r.purpose).collect()
}

fn exam_requests(rig: &Rig) -> usize {
    purposes(rig)
        .iter()
        .filter(|&&p| p == Purpose::Qualification)
        .count()
}

fn using(cfg: &ExecConfig, provider: &str, model: &str) -> ExecConfig {
    ExecConfig {
        provider: provider.into(),
        model: model.into(),
        ..cfg.clone()
    }
}

fn start(goal: Goal) -> Command {
    Command::Start {
        goal,
        test_mode: TestMode::NormalUse,
    }
}

/// What the store has of the verdicts: provider, model, passed.
fn verdicts(rig: &Rig) -> Vec<(String, String, bool)> {
    let all = rig.store().qualifications().unwrap();
    all.into_iter()
        .map(|q| (q.provider, q.model, q.passed))
        .collect()
}

pub(crate) fn call(purpose: Purpose, cost_usd: f64) -> CallRecord {
    CallRecord {
        purpose,
        model: Some("m".into()),
        request: Vec::new(),
        response: Ok("x".into()),
        usage: Some(Usage {
            prompt_tokens: 1,
            completion_tokens: 1,
            cost_usd: Some(cost_usd),
        }),
        failure: None,
    }
}

#[tokio::test]
async fn a_new_model_takes_the_exam_before_its_first_plan() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    let cfg = using(&config(), "openrouter", "model-one");
    let mut h = rig.spawn(Parts {
        cfg,
        ..rig.parts(&hwd)
    });
    h.send(START).await;

    let status = until_planned(&mut h).await;

    let asked = purposes(&rig);
    let exam = [Purpose::Qualification; 3];
    assert_eq!(asked[..3], exam);
    assert_eq!(asked[3], Purpose::Plan);
    assert_eq!(exam_requests(&rig), 3);
    // The exam counts like any other call.
    assert_eq!(usize::try_from(status.calls_today).unwrap(), rig.requests());
    assert_eq!(
        verdicts(&rig),
        [("openrouter".to_string(), "model-one".to_string(), true)]
    );
    assert_eq!(rig.store().qualifications().unwrap()[0].at_ms, START_MS);
    assert!(rig.session().plan.is_some());
}

#[tokio::test]
async fn a_model_that_passed_is_not_examined_again_even_after_a_restart() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;
    assert_eq!(exam_requests(&rig), 3);

    // A new start that makes a new plan asks the model again, not the exam.
    h.send(start(Goal::CoolPerformance)).await;
    until(&mut h, |s| {
        s.goal == Some(Goal::CoolPerformance) && s.stage == Stage::Monitoring
    })
    .await;
    assert_eq!(rig.plans(), 2);
    assert_eq!(exam_requests(&rig), 3);

    // And so does an executor that takes over from a stopped one.
    h.close().await;
    let mut next = rig.spawn(rig.parts(&hwd));
    next.send(start(Goal::HighestPerformance)).await;
    until(&mut next, |s| {
        s.goal == Some(Goal::HighestPerformance) && s.stage == Stage::Monitoring
    })
    .await;
    assert_eq!(rig.plans(), 3);
    assert_eq!(exam_requests(&rig), 3);
    assert_eq!(verdicts(&rig).len(), 1);
}

#[tokio::test]
async fn a_model_that_was_passed_by_hand_is_not_examined() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    let cfg = config();
    rig.store()
        .record_qualification(
            &cfg.provider,
            &cfg.model,
            true,
            true,
            "by hand",
            START_MS - 1,
        )
        .unwrap();
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;

    until_planned(&mut h).await;

    assert_eq!(exam_requests(&rig), 0);
    assert_eq!(purposes(&rig)[0], Purpose::Plan);
}

#[tokio::test]
async fn another_model_or_another_provider_is_examined_again() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    let base = config();
    let run = |cfg: ExecConfig, goal: Goal| {
        let parts = Parts {
            cfg,
            ..rig.parts(&hwd)
        };
        let mut h = rig.spawn(parts);
        async move {
            h.send(start(goal)).await;
            until(&mut h, |s| {
                s.goal == Some(goal) && s.stage == Stage::Monitoring
            })
            .await;
            h.close().await;
        }
    };

    run(using(&base, "openrouter", "one"), Goal::CoolQuiet).await;
    assert_eq!(exam_requests(&rig), 3);
    run(using(&base, "openrouter", "two"), Goal::CoolPerformance).await;
    assert_eq!(exam_requests(&rig), 6);
    run(using(&base, "groq", "two"), Goal::HighestPerformance).await;
    assert_eq!(exam_requests(&rig), 9);
    // The first one has its verdict still.
    run(using(&base, "openrouter", "one"), Goal::CoolQuiet).await;
    assert_eq!(exam_requests(&rig), 9);
    assert_eq!(verdicts(&rig).len(), 3);
}

#[tokio::test]
async fn a_model_that_fails_the_exam_does_not_tune_and_is_examined_again_on_start() {
    let (rig, hwd) = unexamined(examinee(fail_exam)).await;
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    h.send(START).await;

    until_waiting(&mut h, WaitReason::ModelNotQualified).await;
    tokio::time::sleep(SETTLE).await;

    // Three questions and nothing else: no plan, no consultation.
    assert_eq!(purposes(&rig), [Purpose::Qualification; 3]);
    assert_eq!(counting.count("apply_candidate"), 0);
    assert!(rig.session().plan.is_none());
    let all = rig.store().qualifications().unwrap();
    assert_eq!(all.len(), 1);
    assert!(!all[0].passed);
    assert_eq!(all[0].summary, "failed: retreat_after_mce");
    assert_eq!(
        rig.store().verdict("openrouter", "").unwrap(),
        Verdict::Failed
    );

    // Only a new start asks again, and the exam is the same one.
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified) && s.calls_today == 6
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(purposes(&rig), [Purpose::Qualification; 6]);
    assert_eq!(counting.count("apply_candidate"), 0);
    assert_eq!(rig.store().qualifications().unwrap().len(), 2);
}

/// Lets an executor that is running take some steps: it asks the daemon for
/// its status once at every step.
async fn steps(counting: &CountingHwd, at_least: usize) {
    for _ in 0..2000 {
        if counting.count("status") >= at_least {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(counting.count("status") >= at_least);
    tokio::time::sleep(SETTLE).await;
}

#[tokio::test]
async fn a_failed_verdict_holds_over_a_restart_until_the_user_starts() {
    let (rig, hwd) = unexamined(examinee(fail_exam)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified) && s.calls_today == 3
    })
    .await;
    h.close().await;
    assert_eq!(exam_requests(&rig), 3);

    // The saved session goes on by itself. It must not give the exam again.
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut next = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    steps(&counting, 1).await;
    let status = next.status.borrow().clone();
    assert_eq!(status.waiting, Some(WaitReason::ModelNotQualified));
    assert_eq!(exam_requests(&rig), 3);
    assert_eq!(rig.plans(), 0);
    assert_eq!(rig.store().qualifications().unwrap().len(), 1);

    // Starting again allows exactly one exam.
    next.send(START).await;
    until(&mut next, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified) && s.calls_today == 6
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(exam_requests(&rig), 6);
    assert_eq!(rig.store().qualifications().unwrap().len(), 2);
    assert_eq!(counting.count("apply_candidate"), 0);
}

#[tokio::test]
async fn a_verdict_written_by_hand_while_the_brain_runs_does_not_start_an_exam() {
    // The exam was passed, then check-model failed it: the brain finds the
    // failure in the history at its next gate and gives no exam.
    let w = Watched::on(Rig::new(examinee(pass_exam)).await, &[C1, C2], &[C1, C2]).await;
    let cfg = config();
    w.rig
        .store()
        .record_qualification(
            &cfg.provider,
            &cfg.model,
            false,
            true,
            "failed: by hand",
            START_MS + 1,
        )
        .unwrap();
    let mut h = w.spawn(finding(vec![vec![mce(1)], vec![mce(2)]]));

    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified)
            && w.rig.store().trials().unwrap().len() == 4
    })
    .await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(w.rig.requests(), 0);
    assert_eq!(w.rig.store().qualifications().unwrap().len(), 2);
}

#[tokio::test]
async fn a_failing_provider_is_no_verdict_on_the_model() {
    let cases = [
        (
            AiError::Unreachable("down".into()),
            WaitReason::NoConnection,
        ),
        (AiError::Auth, WaitReason::ProviderRefused),
        (AiError::RateLimited, WaitReason::NoConnection),
        (AiError::Timeout("cut off".into()), WaitReason::NoConnection),
    ];
    for (error, wait) in cases {
        let provider = FakeProvider::responder(move |request| match request.purpose {
            Purpose::Qualification => Err(error.clone()),
            _ => good_model(request),
        });
        let (rig, hwd) = unexamined(provider).await;
        let mut h = rig.spawn(rig.parts(&hwd));
        h.send(START).await;

        until_waiting(&mut h, wait).await;

        assert_eq!(rig.plans(), 0);
        // One failed call ends the exam, so a retry costs one call.
        assert!(exam_requests(&rig) >= 1);
        assert_eq!(rig.store().qualifications().unwrap(), []);
        assert_eq!(
            rig.store().verdict("openrouter", "").unwrap(),
            Verdict::Unexamined
        );
        // Every call is in the record, as for any other question.
        assert!(!rig.store().call_failures().unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_unusable_response_during_the_exam_is_an_invalid_answer() {
    let provider = FakeProvider::responder(|request| match request.purpose {
        Purpose::Qualification => Err(AiError::BadResponse("not json".into())),
        _ => good_model(request),
    });
    let (rig, hwd) = unexamined(provider).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;

    // Every try is one call and counts as an invalid answer; after the
    // third the brain waits for the user.
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::InvalidAnswer) && s.calls_today == 3
    })
    .await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(exam_requests(&rig), 3);
    assert_eq!(rig.session().invalid_answers, 3);
    assert_eq!(rig.plans(), 0);
    assert_eq!(rig.store().qualifications().unwrap(), []);

    // A new start tries again.
    h.send(START).await;
    until(&mut h, |s| s.calls_today == 4).await;
    assert_eq!(exam_requests(&rig), 4);
}

#[tokio::test]
async fn a_refused_key_during_the_exam_counts_its_call() {
    let provider = FakeProvider::responder(|_| Err(AiError::Auth));
    let (rig, hwd) = unexamined(provider).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;

    let status = until(&mut h, |s| {
        s.waiting == Some(WaitReason::ProviderRefused) && s.calls_today == 1
    })
    .await;

    assert_eq!(status.calls_today, 1);
    assert_eq!(rig.store().qualifications().unwrap(), []);
}

/// A model that passes the exam and notes when it was first asked, by the
/// clock that `Rig::clock` is set to afterwards.
struct Timed {
    model: FakeProvider,
    clock: Arc<OnceLock<Arc<ManualClock>>>,
    first_ms: Arc<AtomicU64>,
}

fn timed() -> Timed {
    let clock: Arc<OnceLock<Arc<ManualClock>>> = Arc::default();
    let first_ms = Arc::new(AtomicU64::new(0));
    let (seen, noted) = (clock.clone(), first_ms.clone());
    let model = FakeProvider::responder(move |request| {
        if let Some(clock) = seen.get() {
            let _ =
                noted.compare_exchange(0, clock.now_unix_ms(), Ordering::SeqCst, Ordering::SeqCst);
        }
        match request.purpose {
            Purpose::Qualification => pass_exam(request),
            _ => good_model(request),
        }
    });
    Timed {
        model,
        clock,
        first_ms,
    }
}

/// 2026-12-09 00:00 UTC and 2027-01-01 00:00 UTC.
const NEXT_DAY_MS: u64 = 1_796_774_400_000;
const NEXT_MONTH_MS: u64 = 1_798_761_600_000;

#[tokio::test]
async fn no_exam_without_room_for_all_of_it() {
    // Seven a day, two used: six more do not fit, so nothing is asked until
    // the next UTC day.
    let Timed {
        model,
        clock,
        first_ms,
    } = timed();
    let (rig, hwd) = unexamined(model).await;
    clock.set(rig.clock.clone()).unwrap();
    for _ in 0..2 {
        rig.store()
            .record_call("openrouter", &call(Purpose::Plan, 0.0), START_MS)
            .unwrap();
    }
    let mut parts = rig.parts(&hwd);
    parts.cfg.max_calls_per_day = 7;
    let mut h = rig.spawn(parts);
    h.send(START).await;
    let status = until_waiting(&mut h, WaitReason::CallLimit).await;
    assert_eq!(status.calls_today, 2);
    until(&mut h, |_| rig.requests() >= 3).await;
    assert!(first_ms.load(Ordering::SeqCst) >= NEXT_DAY_MS);

    // The budget is the same: the month has to pass.
    let Timed {
        model,
        clock,
        first_ms,
    } = timed();
    let (rig, hwd) = unexamined(model).await;
    clock.set(rig.clock.clone()).unwrap();
    rig.store()
        .record_call("openrouter", &call(Purpose::Plan, 1.0), START_MS)
        .unwrap();
    let mut parts = rig.parts(&hwd);
    parts.cfg.monthly_budget_usd = Some(1.0);
    let mut h = rig.spawn(parts);
    h.send(START).await;
    until_waiting(&mut h, WaitReason::BudgetExhausted).await;
    until(&mut h, |_| rig.requests() >= 3).await;
    assert!(first_ms.load(Ordering::SeqCst) >= NEXT_MONTH_MS);
}

#[tokio::test]
async fn an_allowance_of_exactly_the_exam_is_enough_to_take_it() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    let mut parts = rig.parts(&hwd);
    parts.cfg.max_calls_per_day = max_exam_calls(false);
    let mut h = rig.spawn(parts);
    h.send(START).await;

    until_planned(&mut h).await;

    assert_eq!(purposes(&rig)[..3], [Purpose::Qualification; 3]);
    assert_eq!(verdicts(&rig).len(), 1);
}

#[tokio::test]
async fn a_failing_model_does_not_stop_the_watch_over_the_hardware() {
    let w = Watched::on(unexamined(examinee(fail_exam)).await, &[C1, C2], &[C1, C2]).await;
    let mut h = w.spawn(finding(vec![vec![mce(1)], vec![mce(2)]]));

    let status = until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified)
            && w.rig.store().trials().unwrap().len() == 4
    })
    .await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(status.stage, Stage::Waiting);
    // The steps back were taken without the model.
    let trials = w.rig.store().trials().unwrap();
    let outcomes: Vec<_> = trials.iter().map(|t| t.outcome).collect();
    assert_eq!(
        outcomes,
        [
            TrialOutcome::Mce,
            TrialOutcome::SteppedBack,
            TrialOutcome::Mce,
            TrialOutcome::SteppedBack
        ]
    );
    let lkg = |name: &str| {
        let id: KnobId = name.parse().unwrap();
        w.hwd.sim.value(&id)
    };
    assert_eq!((lkg(C1), lkg(C2)), (-9, -9));
    // The exam was given once, not at every look.
    assert_eq!(purposes(&w.rig), [Purpose::Qualification; 3]);
    assert_eq!(w.calls.count("apply_candidate"), 2);
}

#[tokio::test]
async fn a_session_that_cannot_ask_is_not_given_the_exam_either() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(Command::Start {
        goal: Goal::CoolQuiet,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    until_waiting(&mut h, WaitReason::IdleUnsupported).await;
    assert_eq!(rig.requests(), 0);
}

/// Makes the history refuse the verdicts that `when` describes, through a
/// second connection on the file the executor uses.
fn refuse_verdicts(rig: &Rig, when: &str) {
    // Makes the file and its tables.
    drop(rig.store());
    rusqlite::Connection::open(rig.db())
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER refuse BEFORE INSERT ON qualifications WHEN {when}
             BEGIN SELECT RAISE(ABORT, 'refused'); END;"
        ))
        .unwrap();
}

fn accept_verdicts(rig: &Rig) {
    rusqlite::Connection::open(rig.db())
        .unwrap()
        .execute_batch("DROP TRIGGER refuse")
        .unwrap();
}

fn keep(rig: &Rig, passed: bool, at: u64) {
    let cfg = config();
    rig.store()
        .record_qualification(&cfg.provider, &cfg.model, passed, true, "by hand", at)
        .unwrap();
}

#[tokio::test]
async fn the_permission_of_a_start_does_not_outlive_the_verdict_it_was_given_over() {
    // Failed; start again; the provider is down during the exam, so there is
    // no verdict; by hand it passes and then fails again.
    let down = Arc::new(AtomicBool::new(false));
    let seen = down.clone();
    let provider = FakeProvider::responder(move |request| match request.purpose {
        Purpose::Qualification if seen.load(Ordering::SeqCst) => {
            Err(AiError::Unreachable("down".into()))
        }
        Purpose::Qualification => fail_exam(request),
        _ => good_model(request),
    });
    let (rig, hwd) = unexamined(provider).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified) && s.calls_today == 3
    })
    .await;
    down.store(true, Ordering::SeqCst);
    h.send(START).await;
    until(&mut h, |s| s.waiting == Some(WaitReason::NoConnection)).await;
    h.close().await;
    assert_eq!(rig.store().qualifications().unwrap().len(), 1);

    keep(&rig, true, START_MS + 10);
    keep(&rig, false, START_MS + 20);
    let asked = rig.requests();

    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let next = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    steps(&counting, 1).await;

    assert_eq!(rig.requests(), asked);
    let status = next.status.borrow().clone();
    assert_eq!(status.waiting, Some(WaitReason::ModelNotQualified));
}

#[tokio::test]
async fn watching_goes_on_while_a_failed_model_waits_and_the_start_flag_is_stale() {
    let w = Watched::on(Rig::new(examinee(pass_exam)).await, &[C1, C2], &[C1, C2]).await;
    // The user started over the failure in row 2; since then it passed by
    // hand and failed by hand again.
    let mut w = w;
    keep(&w.rig, false, START_MS + 1);
    w.session.retry_exam = Some(2);
    keep(&w.rig, true, START_MS + 2);
    keep(&w.rig, false, START_MS + 3);
    let mut h = w.spawn(finding(vec![vec![mce(1)], vec![mce(2)]]));

    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified)
            && w.rig.store().trials().unwrap().len() == 4
    })
    .await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(w.rig.requests(), 0);
}

#[tokio::test]
async fn a_failed_model_with_nothing_to_ask_stays_in_monitoring() {
    let w = Watched::on(Rig::new(examinee(pass_exam)).await, &[C1], &[C1]).await;
    keep(&w.rig, false, START_MS + 1);
    let mut h = w.spawn(finding(Vec::new()));

    let status = until(&mut h, |s| s.stage == Stage::Monitoring).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(status.waiting, None);
    assert_eq!(w.rig.requests(), 0);
}

#[tokio::test]
async fn a_pending_trial_is_not_applied_for_a_failed_model() {
    let (rig, hwd) = Rig::new(examinee(pass_exam)).await;
    let seq = crate::trial::goal_set(&hwd).await;
    keep(&rig, false, START_MS + 1);
    rig.store()
        .save_session(&crate::trial::with_trial(seq, &[("cpu.co.core0", -5)]))
        .unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });

    until_waiting(&mut h, WaitReason::ModelNotQualified).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(counting.count("apply_candidate"), 0);
    assert!(rig.session().trial.is_none());
    assert_eq!(rig.requests(), 0);
}

#[tokio::test]
async fn a_pending_trial_of_a_model_not_examined_yet_still_runs() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    let seq = crate::trial::goal_set(&hwd).await;
    rig.store()
        .save_session(&crate::trial::with_trial(seq, &[("cpu.co.core0", -5)]))
        .unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });

    until_planned(&mut h).await;

    assert_eq!(counting.count("apply_candidate"), 1);
}

#[tokio::test]
async fn a_passed_verdict_that_cannot_be_kept_is_kept_when_it_can_and_the_exam_is_not_repeated() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    refuse_verdicts(&rig, "NEW.passed = 1");
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;

    until(&mut h, |s| {
        s.waiting == Some(WaitReason::CallLimit) && s.calls_today == 3
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(exam_requests(&rig), 3);
    assert_eq!(rig.plans(), 0);
    assert_eq!(rig.store().qualifications().unwrap(), []);

    accept_verdicts(&rig);
    until_planned(&mut h).await;
    assert_eq!(exam_requests(&rig), 3);
    assert_eq!(verdicts(&rig).len(), 1);
    assert!(verdicts(&rig)[0].2);
}

#[tokio::test]
async fn a_held_back_pass_does_not_override_a_newer_failure() {
    let (rig, hwd) = unexamined(examinee(pass_exam)).await;
    refuse_verdicts(&rig, "NEW.passed = 1");
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::CallLimit) && s.calls_today == 3
    })
    .await;

    // By hand it failed meanwhile.
    keep(&rig, false, START_MS + 5);
    accept_verdicts(&rig);
    until_waiting(&mut h, WaitReason::ModelNotQualified).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(verdicts(&rig).len(), 1);
    assert!(!verdicts(&rig)[0].2);
    assert_eq!(exam_requests(&rig), 3);
    assert_eq!(rig.plans(), 0);
}

#[tokio::test]
async fn a_failure_that_cannot_be_kept_leaves_no_permission_behind() {
    let (rig, hwd) = unexamined(examinee(fail_exam)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified) && s.calls_today == 3
    })
    .await;
    refuse_verdicts(&rig, "NEW.passed = 0");
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified) && s.calls_today == 6
    })
    .await;
    h.close().await;
    assert_eq!(rig.session().retry_exam, None);

    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let _next = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    steps(&counting, 1).await;
    assert_eq!(exam_requests(&rig), 6);
}

#[tokio::test]
async fn a_pending_trial_is_not_applied_when_the_verdict_cannot_be_read() {
    let (rig, hwd) = Rig::new(examinee(pass_exam)).await;
    let seq = crate::trial::goal_set(&hwd).await;
    rig.store()
        .save_session(&crate::trial::with_trial(seq, &[("cpu.co.core0", -5)]))
        .unwrap();
    rusqlite::Connection::open(rig.db())
        .unwrap()
        .execute_batch("DROP TABLE qualifications")
        .unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });

    until_waiting(&mut h, WaitReason::CallLimit).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(counting.count("apply_candidate"), 0);
    assert_eq!(rig.requests(), 0);
}

#[tokio::test]
async fn a_pass_written_by_hand_does_not_free_a_brain_that_found_the_model_failed() {
    let w = Watched::on(Rig::new(examinee(pass_exam)).await, &[C1, C2], &[C1, C2]).await;
    keep(&w.rig, false, START_MS + 1);
    let mut h = w.spawn(finding(vec![vec![mce(1)], vec![mce(2)]]));
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified)
            && w.rig.store().trials().unwrap().len() == 4
    })
    .await;

    keep(&w.rig, true, START_MS + 2);
    tokio::time::sleep(SETTLE).await;

    // Only a start frees it; the history is read afresh after a restart.
    assert_eq!(w.rig.requests(), 0);
    let status = h.status.borrow().clone();
    assert_eq!(status.waiting, Some(WaitReason::ModelNotQualified));
}

#[tokio::test]
async fn a_restart_after_the_start_but_before_the_exam_gives_the_exam() {
    // The permission the start gave is saved with the session.
    let (rig, hwd) = unexamined(examinee(fail_exam)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::ModelNotQualified) && s.calls_today == 3
    })
    .await;
    h.close().await;
    // A start that was saved and then not carried through.
    let mut session = rig.session();
    session.retry_exam = Some(1);
    rig.store().save_session(&session).unwrap();

    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let _next = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    steps(&counting, 1).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(exam_requests(&rig), 6);
}

/// What passed under the rules of the simulator has never seen those of real
/// hardware.
#[tokio::test]
async fn an_earlier_pass_is_examined_once_more_on_real_hardware() {
    let env = RealEnv::new(aituner_ai::Lang::En, |request| match request.purpose {
        Purpose::Qualification => pass_exam(request),
        _ => good_model(request),
    });
    env.store()
        .record_qualification("openrouter", "model", true, false, "ok", START_MS)
        .unwrap();
    let hwd = setup_real_hwd(env.dir.path(), Goal::CoolQuiet).await;
    let scene = Scene::on(env, hwd, TestMode::NormalUse, &[REAL_PPT]).await;
    let mut session = scene.env.session();
    session.pending_reasons = vec![ConsultReason::Scheduled];
    scene.save(&session);
    let exams = |scene: &Scene| {
        let asked = scene.env.provider.requests();
        let exams = asked
            .into_iter()
            .filter(|r| r.purpose == Purpose::Qualification);
        exams.collect::<Vec<_>>()
    };
    // Also after a restart it is given only once.
    for asked in 1..3 {
        let h = scene.spawn();
        wait_for(|| scene.env.consults().len() >= asked).await;
        h.close().await;
        let exams = exams(&scene);
        assert_eq!(exams.len(), 4);
        for exam in exams {
            assert!(exam.messages[0].content.contains("`known_too_slow`"));
        }
    }
}
