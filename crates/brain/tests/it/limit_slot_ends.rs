//! What ends an attempt of the slot's limit trial from outside, what may
//! leave the slot, and what happens to the trials beside it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{
    AiError, CompletionRequest, ConsultReason, Purpose, RejectReason, Rejected, TrialOutcome,
};
use aituner_brain::{Clock, Command, HistoryStore, Interrupt, PendingTrial, Session};
use aituner_platform::Activity;
use aituner_schema::{ApiError, EventKind, Goal, KnobChange, RevertReason, TestMode, WaitReason};

use crate::executor::good_model;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_PPT, REAL_TDC, RunFault};
use crate::usage::{FakeUse, Reading};

/// Every reason the model was asked with about `knob` at `value`.
fn told(scene: &Scene, knob: &str, value: i32) -> Vec<RejectReason> {
    let consults = scene.env.consults();
    consults
        .iter()
        .filter_map(|c| refused_as(c, knob, value))
        .collect()
}

/// A trial of `changes`, of values that are all kept at zero.
fn co_trial(mode: TestMode, changes: &[(&str, i32)]) -> PendingTrial {
    let base: Vec<_> = changes.iter().map(|&(knob, _)| (knob, 0)).collect();
    make_trial_session(Goal::HighestPerformance, mode, 0, &[], changes, &base)
        .trial
        .unwrap()
}

// A limit trial that no slot holds yet.

#[tokio::test]
async fn an_old_limit_trial_is_not_applied_when_a_knob_read_fails() {
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], Vec::new()).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.trial = Some(saved_limit_trial());
    scene.save(&session);
    let client = Arc::downgrade(&scene.client);
    let reads = Mutex::new(0);
    scene.client.on_call(
        "knobs",
        Box::new(move || {
            let mut reads = reads.lock().unwrap();
            *reads += 1;
            if let Some(client) = client.upgrade() {
                client.set_failing("knobs", *reads == 1);
            }
        }),
    );
    // The user is at the computer all the time.
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 0);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert!(scene.env.session().trial.is_none());
}

#[tokio::test]
async fn a_second_old_limit_trial_is_not_lost_silently() {
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], Vec::new()).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    let mut second = saved_limit_trial();
    second.changes = vec![change(REAL_PPT, 950)];
    session.trial = Some(second);
    scene.save(&session);
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 0);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert_eq!(scene.outcomes(REAL_PPT, 950), [TrialOutcome::Untested]);
}

// A limit trial that a decision made while the plan is through.

#[tokio::test]
async fn a_limit_trial_proposed_while_monitoring_runs() {
    for mode in BOTH_MODES {
        let scene = Scene::new(mode, &[REAL_PPT], vec![propose(&[(REAL_PPT, 900)])]).await;
        let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
        session.phase_index = 1;
        session.done_knobs = vec![id(REAL_PPT)];
        session.pending_reasons = vec![ConsultReason::Scheduled];
        scene.save(&session);
        let h = scene.spawn();
        wait_for(|| scene.waiting().is_some()).await;
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        assert_eq!(scene.applies(), 1, "{mode:?}");
    }
}

#[tokio::test]
async fn a_put_off_trial_proposed_while_monitoring_is_tried_again() {
    let co0 = co(0);
    let knobs = [co0.as_str()];
    let scene = Scene::new(TestMode::NormalUse, &knobs, Vec::new()).await;
    keep_real_step(&scene.hwd, &[(&co0, -5)]).await;
    keep_real_step(&scene.hwd, &[(&co0, -10)]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.phase_index = 1;
    session.done_knobs = vec![id(&co0)];
    // A step back toward stability, which needs no load of ours.
    session.deferred_trial = Some(co_trial(TestMode::NormalUse, &[(&co0, -5)]));
    scene.save(&session);
    let h = scene.spawn();
    wait_for(|| h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    wait_for(|| scene.applies() == 1).await;
    h.close().await;
}

// A thermal trip of the trial, read when the trial is off the hardware again.

pub(crate) fn trip() -> EventKind {
    EventKind::ThermalTrip {
        metric: "cpu.temp_c".parse().unwrap(),
        value_c: 99.0,
        limit_c: 95.0,
        cooling: std::collections::BTreeMap::new(),
    }
}

async fn assert_the_trip_ended_it(scene: &Scene, h: crate::support::ExecHarness) {
    wait_for(|| scene.waiting().is_none() && scene.env.session().trial.is_none()).await;
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 1);
    assert!(
        scene
            .outcomes(REAL_PPT, 900)
            .contains(&TrialOutcome::Thermal),
        "{:?}",
        scene.outcomes(REAL_PPT, 900)
    );
    assert!(!scene.passed(REAL_PPT, 900));
    // The same values wait before they are tried again, and the speed at
    // factory is measured anew, wherever the trip was read.
    let session = scene.env.session();
    assert!(waits_over_heat(&session, &[change(REAL_PPT, 900)]));
    assert_eq!(session.speed.reference, None);
}

fn waits_over_heat(session: &Session, changes: &[KnobChange]) -> bool {
    let mut tries = session.load_deaths.iter();
    tries.any(|t| t.changes == changes && t.repeats.hot && t.repeats.since_ms.is_some())
}

#[tokio::test]
async fn a_thermal_trip_seen_after_a_restart_of_the_brain_ends_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let brain = h.task.abort_handle();
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            brain.abort();
        }
    }));
    scene.away();
    wait_for(|| h.task.is_finished()).await;
    scene.client.inject_event(trip());
    let h = scene.spawn();
    assert_the_trip_ended_it(&scene, h).await;
}

#[tokio::test]
async fn a_thermal_trip_seen_after_the_daemon_did_not_answer_ends_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let client = scene.client.clone();
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            client.inject_event(trip());
            client.set_failing("status", true);
        }
    }));
    scene.away();
    wait_for(|| scene.applies() == 1).await;
    pass_time(&h, Duration::from_secs(120)).await;
    scene.client.set_failing("status", false);
    assert_the_trip_ended_it(&scene, h).await;
}

#[tokio::test]
async fn a_thermal_trip_as_the_user_returns_ends_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let (user, client) = (scene.user.clone(), scene.client.clone());
    cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), move || {
        // The trip is logged before anything takes the candidate off.
        client.inject_event(trip());
        client.set_failing("revert", true);
        user.set(aituner_platform::Activity::Active);
    });
    scene.away();
    assert_the_trip_ended_it(&scene, h).await;
}

/// A trip of a limit that goes back to factory is a failure there, wherever
/// the trial is when it is read.
#[tokio::test]
async fn a_late_trip_at_factory_limits_counts_as_a_failure_there() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Read {
        AfterARestart,
        OnceTheDaemonAnswers,
        /// The trial is back in the slot, off the hardware.
        AfterTheUserReturned,
    }
    for read in [
        Read::AfterARestart,
        Read::OnceTheDaemonAnswers,
        Read::AfterTheUserReturned,
    ] {
        let answers = vec![propose(&[(REAL_PPT, 1000)])];
        let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], answers).await;
        keep_real_step(&scene.hwd, &[(REAL_PPT, 900)]).await;
        let mut h = scene.spawn();
        wait_for(|| scene.waiting().is_some()).await;
        let (brain, client) = (h.task.abort_handle(), scene.client.clone());
        let (user, overheat) = (scene.user.clone(), crate::chains::overheat(&scene));
        cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), move || {
            // The trip is in the log before what takes the values off.
            overheat();
            match read {
                Read::AfterARestart => brain.abort(),
                Read::OnceTheDaemonAnswers => client.set_failing("status", true),
                Read::AfterTheUserReturned => {
                    client.set_failing("events_since", true);
                    user.set(aituner_platform::Activity::Active);
                }
            }
        });
        scene.away();
        if read == Read::AfterARestart {
            wait_for(|| h.task.is_finished()).await;
            h = scene.spawn();
        } else {
            wait_for(|| scene.applies() == 1).await;
            pass_time(&h, Duration::from_secs(120)).await;
            if read == Read::AfterTheUserReturned {
                let waits = scene.waiting().expect("back in the slot");
                assert!(waits.limit_factory.is_empty() && waits.attempt.is_some());
            }
            scene.client.set_failing("status", false);
            scene.client.set_failing("events_since", false);
        }
        wait_for(|| {
            scene
                .outcomes(REAL_PPT, 1000)
                .contains(&TrialOutcome::Thermal)
        })
        .await;
        h.close().await;
        let failures = scene.env.session().speed.factory_failures;
        assert_eq!(failures, [TrialOutcome::Thermal], "{read:?}");
    }
}

#[tokio::test]
async fn a_thermal_trip_while_the_trial_only_waits_is_not_blamed_on_it() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    scene.client.inject_event(trip());
    wait_for(|| scene.env.consults().len() == 2).await;
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Passed]);
}

#[tokio::test]
async fn a_thermal_trip_outweighs_a_write_that_failed_in_the_same_run() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let (client, core) = (scene.client.clone(), scene.hwd.hwd.clone());
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            client.inject_event(mismatch_event());
            client.inject_event(trip());
            // As the daemon does over a trip.
            let mut core = core.try_lock().unwrap();
            core.revert_to_lkg(RevertReason::Thermal).unwrap();
        }
    }));
    scene.away();
    wait_for(|| scene.waiting().is_none() && scene.env.session().trial.is_none()).await;
    h.close().await;
    assert!(
        scene
            .outcomes(REAL_PPT, 900)
            .contains(&TrialOutcome::Thermal),
        "{:?}",
        scene.outcomes(REAL_PPT, 900)
    );
}

#[tokio::test]
async fn a_thermal_trip_after_an_attempt_ended_is_not_blamed_on_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let user = scene.user.clone();
    cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), move || {
        user.set(aituner_platform::Activity::Active)
    });
    scene.away();
    wait_for(|| scene.outcomes(REAL_PPT, 900) == [TrialOutcome::Interrupted]).await;
    pass_time(&h, HOUR).await;
    scene.client.inject_event(trip());
    pass_time(&h, HOUR).await;
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert!(
        !scene
            .outcomes(REAL_PPT, 900)
            .contains(&TrialOutcome::Thermal)
    );
}

#[tokio::test]
async fn a_trip_is_not_blamed_on_a_trial_that_was_never_sent() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    scene
        .client
        .set_refusing("reserve_candidate", ApiError::StateChanged);
    let client = Arc::downgrade(&scene.client);
    let once = Mutex::new(Some(()));
    scene.client.on_call(
        "reserve_candidate",
        Box::new(move || {
            if let Some(client) = client.upgrade()
                && once.lock().unwrap().take().is_some()
            {
                client.inject_event(trip());
            }
        }),
    );
    scene.away();
    // Refused, it is tried again for as long as simulated time runs on.
    wait_for(|| scene.client.count("reserve_candidate") >= 1).await;
    scene.client.set_refusing_none("reserve_candidate");
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Passed]);
}

#[tokio::test]
async fn a_trip_after_a_stop_that_came_before_the_apply_is_not_blamed_on_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let (commands, client) = (h.commands.clone(), Arc::downgrade(&scene.client));
    // Taken at the first call: a sender kept here would hold the brain open.
    let once = Mutex::new(Some(commands));
    scene.client.on_call(
        "reserve_candidate",
        Box::new(move || {
            if let Some(commands) = once.lock().unwrap().take() {
                commands.try_send(Command::Stop).unwrap();
                if let Some(client) = client.upgrade() {
                    client.inject_event(trip());
                }
            }
        }),
    );
    scene.away();
    wait_for(|| scene.env.session().user_stopped).await;
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Passed]);
}

// A value that is kept already.

/// `PPT 900` waiting for the user to leave, next to a tuned core.
async fn waiting_ppt_next_to_a_tuned_core() -> (Scene, crate::support::ExecHarness) {
    let co0 = co(0);
    let knobs = [REAL_PPT, co0.as_str()];
    let answers = vec![propose(&[(REAL_PPT, 900)])];
    let scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    keep_real_step(&scene.hwd, &[(&co0, -5)]).await;
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    (scene, h)
}

async fn assert_kept_once(scene: &Scene) {
    assert_eq!(scene.applies(), 1);
    assert_eq!(scene.client.count("promote"), 1);
    assert_eq!(scene.lkg(REAL_PPT).await, 900);
    assert!(!scene.passed(REAL_PPT, 900), "no verdict of ours kept it");
    assert_eq!(scene.waiting(), None);
    assert!(scene.env.session().co_recheck, "the re-test stays due");
    assert!(
        told(scene, REAL_PPT, 900).contains(&RejectReason::AlreadyKept),
        "{:?}",
        told(scene, REAL_PPT, 900)
    );
}

#[tokio::test]
async fn a_value_kept_with_the_reply_lost_is_not_applied_again() {
    let (scene, h) = waiting_ppt_next_to_a_tuned_core().await;
    scene.client.lose_next_reply("promote");
    scene.away();
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    assert_kept_once(&scene).await;
}

#[tokio::test]
async fn a_value_kept_as_the_brain_ended_is_not_applied_again() {
    let (scene, h) = waiting_ppt_next_to_a_tuned_core().await;
    let brain = h.task.abort_handle();
    let once = Mutex::new(Some(()));
    scene.client.lose_next_reply("promote");
    let client = Arc::downgrade(&scene.client);
    scene.client.on_call(
        "events_since",
        Box::new(move || {
            if client.upgrade().is_some_and(|c| c.count("promote") == 1)
                && once.lock().unwrap().take().is_some()
            {
                brain.abort();
            }
        }),
    );
    scene.away();
    wait_for(|| h.task.is_finished()).await;
    let h = scene.spawn();
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    assert_kept_once(&scene).await;
}

// A value the daemon cannot write or verify.

fn mismatch_event() -> EventKind {
    EventKind::ReadbackMismatch {
        knob: id(REAL_PPT),
        wrote: 900,
        read: 950,
    }
}

/// Every apply is refused with `error`, and `event` is logged for it.
pub(crate) fn refuse_applies(scene: &Scene, error: ApiError, event: Option<EventKind>) {
    scene.client.set_refusing("apply_candidate", error);
    let client = Arc::downgrade(&scene.client);
    scene.client.on_call(
        "apply_candidate",
        Box::new(move || {
            if let (Some(client), Some(event)) = (client.upgrade(), &event) {
                client.inject_event(event.clone());
            }
        }),
    );
}

async fn ten_pauses(scene: &Scene, h: &crate::support::ExecHarness) {
    for _ in 0..10 {
        scene.away();
        pass_time(h, HOUR).await;
        scene.back();
        pass_time(h, HOUR).await;
    }
}

#[tokio::test]
async fn a_value_that_cannot_be_written_or_verified_ends_the_trial() {
    let mismatch = ApiError::ReadbackMismatch {
        knob: id(REAL_PPT),
        wrote: 900,
        read: 950,
    };
    for refused in [Some(mismatch), None] {
        let case = format!("{refused:?}");
        let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
        match refused {
            Some(error) => refuse_applies(&scene, error, Some(mismatch_event())),
            // A write that fails on the hardware, as the daemon reports it.
            None => fail_the_write(&scene),
        }
        ten_pauses(&scene, &h).await;
        h.close().await;
        assert_eq!(scene.applies(), 1, "{case}");
        assert_eq!(scene.waiting(), None, "{case}");
        let asked = scene.env.consults();
        let for_it = asked
            .iter()
            .filter(|c| refused_as(c, REAL_PPT, 900) == Some(RejectReason::NotWritten))
            .count();
        assert_eq!(for_it, 1, "{case}: {:?}", told(&scene, REAL_PPT, 900));
        let errors = asked
            .iter()
            .filter(|c| c.reasons.contains(&ConsultReason::ErrorEvent))
            .count();
        assert!(errors <= 1, "{case}: {errors}");
        assert!(
            scene.env.store().failure_points().unwrap().is_empty(),
            "{case}"
        );
    }
}

/// The write of every apply fails on the hardware; what the daemon writes to
/// take it back goes through.
fn fail_the_write(scene: &Scene) {
    let cpu = scene.hwd.cpu.clone();
    scene
        .client
        .on_call("apply_candidate", Box::new(move || cpu.fail_next_write()));
}

/// As the daemon refuses before it writes anything: no event is logged.
pub(crate) fn not_yet() -> ApiError {
    ApiError::hardware("boot/resume reapply pending")
}

#[tokio::test]
async fn a_refusal_before_any_write_keeps_the_limit_trial() {
    // Nothing logged, or a candidate taken back for another reason.
    let other = EventKind::CandidateReverted {
        reason: RevertReason::Requested,
    };
    for event in [None, Some(other)] {
        let case = format!("{event:?}");
        let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
        refuse_applies(&scene, not_yet(), event);
        scene.away();
        pass_time(&h, 8 * HOUR).await;
        assert_eq!(scene.applies(), 3, "{case}");
        assert!(scene.waiting().is_some(), "{case}");
        assert_eq!(scene.outcomes(REAL_PPT, 900), [], "{case}");
        assert_eq!(told(&scene, REAL_PPT, 900), [], "{case}");
        let errors = scene
            .env
            .consults()
            .iter()
            .filter(|c| c.reasons.contains(&ConsultReason::ErrorEvent))
            .count();
        assert_eq!(errors, 2, "{case}");
        assert_not_asked_for_ever(&scene);
        // Once the daemon takes it, the same trial runs.
        scene.client.set_refusing_none("apply_candidate");
        scene.back();
        pass_time(&h, HOUR).await;
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

#[tokio::test]
async fn a_failed_write_with_an_unread_log_is_decided_at_the_next_attempt() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    // A newer daemon says it in the answer itself.
    scene.client.pretend_previous_version();
    let (cpu, client) = (scene.hwd.cpu.clone(), Arc::downgrade(&scene.client));
    let first = Mutex::new(Some(()));
    scene.client.on_call(
        "apply_candidate",
        Box::new(move || {
            cpu.fail_next_write();
            if let Some(client) = client.upgrade()
                && first.lock().unwrap().take().is_some()
            {
                client.set_failing("events_since", true);
            }
        }),
    );
    scene.away();
    wait_for(|| scene.applies() == 1).await;
    pass_time(&h, Duration::from_secs(60)).await;
    assert!(scene.waiting().is_some(), "{:?}", scene.env.session());
    assert_eq!(scene.outcomes(REAL_PPT, 900), []);
    scene.client.set_failing("events_since", false);
    wait_for(|| scene.waiting().is_none() && scene.env.session().trial.is_none()).await;
    ten_pauses(&scene, &h).await;
    h.close().await;
    assert_eq!(scene.applies(), 2);
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Rejected]);
    assert!(told(&scene, REAL_PPT, 900).contains(&RejectReason::NotWritten));
}

/// Within the hour only a few consultations were asked for at once; the rest
/// kept to their schedule.
fn assert_not_asked_for_ever(scene: &Scene) {
    let at_once: Vec<_> = scene
        .env
        .consults()
        .into_iter()
        .map(|c| c.reasons)
        .filter(|reasons| reasons != &[ConsultReason::Scheduled])
        .collect();
    assert!(at_once.len() <= 4, "{} {at_once:?}", at_once.len());
}

#[tokio::test]
async fn a_model_that_keeps_proposing_what_cannot_be_written_is_not_asked_for_ever() {
    let knobs = [REAL_PPT];
    let answers = vec![propose(&[(REAL_PPT, 900)]); 20];
    let scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    let mismatch = ApiError::ReadbackMismatch {
        knob: id(REAL_PPT),
        wrote: 900,
        read: 950,
    };
    refuse_applies(&scene, mismatch, Some(mismatch_event()));
    scene.away();
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_not_asked_for_ever(&scene);
}

#[tokio::test]
async fn a_mismatch_the_daemon_finds_during_a_run_ends_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let client = scene.client.clone();
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            client.inject_event(mismatch_event());
        }
    }));
    scene.away();
    wait_for(|| scene.waiting().is_none() && scene.env.session().trial.is_none()).await;
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 1);
    assert!(!scene.passed(REAL_PPT, 900));
    assert!(told(&scene, REAL_PPT, 900).contains(&RejectReason::NotWritten));
}

#[tokio::test]
async fn a_write_that_fails_on_another_value_is_still_told_of_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let mismatch = ApiError::ReadbackMismatch {
        knob: id(&co(0)),
        wrote: -5,
        read: 0,
    };
    refuse_applies(&scene, mismatch, None);
    ten_pauses(&scene, &h).await;
    h.close().await;
    assert_eq!(scene.applies(), 1);
    assert_eq!(scene.waiting(), None);
    assert!(
        told(&scene, REAL_PPT, 900).contains(&RejectReason::NotWritten),
        "{:?}",
        scene.env.consults()
    );
}

#[tokio::test]
async fn a_failed_write_tells_of_the_other_values_of_the_trial_too() {
    let knobs = [REAL_PPT, REAL_TDC];
    let answers = vec![propose(&[(REAL_PPT, 900), (REAL_TDC, 900)])];
    let scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    let mismatch = ApiError::ReadbackMismatch {
        knob: id(REAL_PPT),
        wrote: 900,
        read: 950,
    };
    refuse_applies(&scene, mismatch, None);
    ten_pauses(&scene, &h).await;
    h.close().await;
    assert_eq!(scene.applies(), 1);
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Rejected]);
    assert_eq!(scene.outcomes(REAL_TDC, 900), [TrialOutcome::Untested]);
    let consults = scene.env.consults();
    let dropped = Rejected::WaitingTrialDropped {
        knobs: vec![id(REAL_TDC)],
    };
    assert!(
        consults.iter().any(|c| c.rejections.contains(&dropped)),
        "{consults:?}"
    );
}

#[tokio::test]
async fn a_kept_value_that_cannot_be_put_back_says_nothing_of_the_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let client = scene.client.clone();
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            // The daemon failed to restore what is kept, not to write 900.
            client.inject_event(EventKind::ReadbackMismatch {
                knob: id(REAL_PPT),
                wrote: 1000,
                read: 950,
            });
        }
    }));
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert!(!told(&scene, REAL_PPT, 900).contains(&RejectReason::NotWritten));
}

#[tokio::test]
async fn a_value_that_never_holds_under_load_is_not_asked_about_for_ever() {
    let knobs = [REAL_PPT];
    let answers = vec![propose(&[(REAL_PPT, 900)]); 20];
    let scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    let client = scene.client.clone();
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load {
            client.inject_event(mismatch_event());
        }
    }));
    scene.away();
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_not_asked_for_ever(&scene);
}

#[tokio::test]
async fn a_daemon_that_cannot_be_reached_leaves_the_trial_waiting() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    scene.client.set_failing("apply_candidate", true);
    scene.away();
    pass_time(&h, HOUR).await;
    assert!(scene.waiting().is_some() || scene.env.session().trial.is_some());
    scene.client.set_failing("apply_candidate", false);
    // An answer that never came was counted like any broken attempt, and
    // after a few the trial is held for the next absence.
    scene.back();
    pass_time(&h, HOUR).await;
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

// Trials beside the limit trial.

/// The CO trial `-5` of core 0 is pending in idle-only mode next to the
/// waiting limit trial, and the model is scripted with `answers`.
async fn beside_the_slot(answers: Vec<String>) -> (Scene, String) {
    let co0 = co(0);
    let knobs = [REAL_PPT, co0.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, answers).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.trial = Some(co_trial(TestMode::IdleOnly, &[(&co0, -5)]));
    scene.save(&session);
    (scene, co0)
}

#[tokio::test]
async fn a_trial_set_aside_for_the_limit_trial_outlives_its_failure() {
    let (scene, co0) = beside_the_slot(Vec::new()).await;
    scene.bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        },
    );
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(&co0, -5)).await;
    h.close().await;
    assert!(!scene.passed(REAL_PPT, 900));
    let before = &scene.env.consults()[0];
    assert!(before.reasons.contains(&ConsultReason::ErrorEvent));
}

/// The same, but the answer to the failure decides about the trial set aside.
async fn decided_after_the_failure(answer: String) -> (Scene, String) {
    let (scene, co0) = beside_the_slot(vec![answer]).await;
    scene.bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        },
    );
    scene.away();
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    (scene, co0)
}

#[tokio::test]
async fn finishing_a_knob_of_a_trial_set_aside_drops_it() {
    let (scene, co0) = decided_after_the_failure(decision_json(&[], &[(&co(0), 0)], "done")).await;
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::Untested]);
    assert!(scene.env.session().held_trials.is_empty());
    assert_eq!(scene.lkg(&co0).await, 0);
}

#[tokio::test]
async fn another_value_of_a_knob_of_a_trial_set_aside_drops_it() {
    let (scene, co0) = decided_after_the_failure(propose(&[(&co(0), -3)])).await;
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::Untested]);
    assert!(scene.passed(&co0, -3));
}

/// A CO trial of cores 0 and 1 that waits for core 1, and the answer to the
/// consultation made meanwhile.
async fn parked(answer: String) -> (Scene, String, String) {
    let (co0, co1, co2) = (co(0), co(1), co(2));
    let knobs = [co0.as_str(), co1.as_str(), co2.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, vec![answer]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    session.trial = Some(co_trial(TestMode::IdleOnly, &[(&co0, -5), (&co1, -5)]));
    scene.save(&session);
    scene.client.hide_knob(&co1);
    scene.away();
    (scene, co0, co1)
}

async fn assert_the_parked_trial_is_gone(scene: &Scene, co0: &str, co1: &str) {
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    scene.client.show_hidden_knob();
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 0);
    assert!(scene.env.session().trial.is_none());
    assert_eq!(scene.outcomes(co0, -5), [TrialOutcome::Untested]);
    assert_eq!(scene.lkg(co0).await, 0);
    assert_eq!(scene.lkg(co1).await, 0);
}

#[tokio::test]
async fn finishing_a_knob_drops_the_trial_that_waits_for_another() {
    let (scene, co0, co1) = parked(decision_json(&[], &[(&co(0), 0)], "done")).await;
    assert_the_parked_trial_is_gone(&scene, &co0, &co1).await;
}

#[tokio::test]
async fn a_plan_without_its_knobs_drops_the_trial_that_waits_for_one() {
    let (scene, co0, co1) = parked(revision(TestMode::IdleOnly, &[&co(2)])).await;
    assert_the_parked_trial_is_gone(&scene, &co0, &co1).await;
}

#[tokio::test]
async fn an_error_that_ends_a_trial_waiting_for_a_knob_is_told_with_it() {
    for restart in [false, true] {
        let (scene, co0, co1) = parked(decision_json(&[], &[], "wait")).await;
        let mut session = scene.env.session();
        session.pending_reasons.clear();
        scene.save(&session);
        let h = scene.spawn();
        wait_for(|| h.status.borrow().missing_knobs == [id(&co1)]).await;
        let h = if restart {
            h.close().await;
            scene
                .client
                .inject_event(EventKind::KernelErrorsInPreviousBoot {
                    mce: 1,
                    nvidia_xid: 0,
                    samples: Vec::new(),
                });
            scene.spawn()
        } else {
            scene.bench.push_error(aituner_platform::KernelError {
                kind: aituner_platform::KernelErrorKind::Mce,
                at_unix_ms: h.clock.now_unix_ms() + 1,
                line: "mce".into(),
                cpu: None,
            });
            h
        };
        let told_of_it = || {
            let asked = scene.env.consults();
            asked
                .into_iter()
                .find(|c| c.reasons.contains(&ConsultReason::ErrorEvent))
        };
        wait_for(|| told_of_it().is_some()).await;
        h.close().await;
        assert_eq!(
            scene.outcomes(&co0, -5),
            [TrialOutcome::Untested],
            "{restart}"
        );
        // Told with the error, or with what was asked before it.
        let asked = scene.env.consults();
        let dropped = asked.iter().flat_map(|c| &c.rejections).any(|r| {
            matches!(r, aituner_ai::Rejected::WaitingTrialDropped { knobs }
                if knobs == &[id(&co0), id(&co1)])
        });
        assert!(dropped, "{restart}: {asked:?}");
        assert_eq!(scene.applies(), 0);
    }
}

#[tokio::test]
async fn an_error_ends_a_trial_set_aside_that_has_since_lost_a_knob() {
    let (co0, co1) = (co(0), co(1));
    let knobs = [co0.as_str(), co1.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.held_trials = vec![co_trial(TestMode::IdleOnly, &[(&co1, -5)])];
    session.pending_reasons = vec![ConsultReason::ErrorEvent];
    scene.save(&session);
    scene.client.hide_knob(&co1);
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    h.close().await;
    assert!(scene.env.session().held_trials.is_empty());
    assert_eq!(scene.outcomes(&co1, -5), [TrialOutcome::Untested]);
}

#[tokio::test]
async fn a_trial_set_aside_is_judged_from_what_is_kept_when_it_is_taken_up() {
    let co0 = co(0);
    let knobs = [co0.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    // Set aside while -8 was kept; the core has been stepped back to 0 since.
    let mut set_aside = co_trial(TestMode::IdleOnly, &[(&co0, -5)]);
    set_aside.base.insert(id(&co0), -8);
    session.held_trials = vec![set_aside];
    scene.save(&session);
    scene.bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        },
    );
    scene.away();
    let h = scene.spawn();
    wait_for(|| !scene.outcomes(&co0, -5).is_empty()).await;
    h.close().await;
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::ComputeMismatch]);
}

#[tokio::test]
async fn a_trip_on_a_trial_that_lost_a_knob_over_a_restart_is_thermal() {
    let (co0, co1) = (co(0), co(1));
    let knobs = [co0.as_str(), co1.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    // Left on the hardware by the brain that ended; the daemon took it back.
    let mut on = co_trial(TestMode::IdleOnly, &[(&co0, -5), (&co1, -5)]);
    on.candidate_id = Some("before".into());
    on.applied_ms = Some(scene.env.clock.now_unix_ms());
    session.trial = Some(on);
    scene.save(&session);
    scene.client.hide_knob(&co1);
    scene.client.inject_event(trip());
    let h = scene.spawn();
    wait_for(|| scene.env.session().trial.is_none()).await;
    h.close().await;
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::Thermal]);
    assert_eq!(scene.outcomes(&co1, -5), [TrialOutcome::Thermal]);
    let changes = [change(&co0, -5), change(&co1, -5)];
    assert!(waits_over_heat(&scene.env.session(), &changes));
}

#[tokio::test]
async fn proposing_the_value_of_a_trial_set_aside_again_carries_it_on() {
    let (scene, co0) = decided_after_the_failure(propose(&[(&co(0), -5)])).await;
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::Passed]);
}

#[tokio::test]
async fn an_error_seen_while_monitoring_ends_the_parked_trial_openly() {
    let (co0, co1) = (co(0), co(1));
    let knobs = [co0.as_str(), co1.as_str()];
    let env = RealEnv::new(EN, |req: &CompletionRequest| {
        if req.purpose == Purpose::Decision {
            return Err(AiError::Unreachable("down".into()));
        }
        good_model(req)
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let scene = Scene::on(env, hwd, TestMode::IdleOnly, &knobs).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    // Every phase is done, so the brain is monitoring.
    session.phase_index = 1;
    session.trial = Some(co_trial(TestMode::IdleOnly, &[(&co0, -5), (&co1, -5)]));
    scene.save(&session);
    scene.client.hide_knob(&co1);
    let h = scene.spawn();
    wait_for(|| h.status.borrow().missing_knobs == [id(&co1)]).await;
    scene.bench.push_error(aituner_platform::KernelError {
        kind: aituner_platform::KernelErrorKind::Mce,
        at_unix_ms: h.clock.now_unix_ms() + 1,
        line: "mce".into(),
        cpu: None,
    });
    wait_for(|| scene.env.session().trial.is_none()).await;
    h.close().await;
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::Untested]);
    let pending = scene.env.session().pending_rejections;
    assert!(
        pending
            .iter()
            .any(|r| matches!(r, aituner_ai::Rejected::WaitingTrialDropped { .. })),
        "{pending:?}"
    );
}

#[tokio::test]
async fn an_error_right_after_a_limit_trial_took_a_parked_ones_place_is_not_its_end() {
    let (co0, co1) = (co(0), co(1));
    let knobs = [REAL_PPT, co0.as_str(), co1.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.trial = Some(co_trial(TestMode::IdleOnly, &[(&co0, -5), (&co1, -5)]));
    scene.save(&session);
    scene.client.hide_knob(&co1);
    let (client, db) = (Arc::downgrade(&scene.client), scene.env.db.clone());
    let once = Mutex::new(Some(()));
    scene.client.on_call(
        "events_since",
        Box::new(move || {
            let store = HistoryStore::open(&db).unwrap();
            let taken = store.load_session().unwrap().is_some_and(|s| {
                s.trial
                    .is_some_and(|t| t.limit_trial && t.applied_ms.is_none())
            });
            if taken
                && once.lock().unwrap().take().is_some()
                && let Some(client) = client.upgrade()
            {
                client.inject_event(EventKind::RevertFailed {
                    message: "no".into(),
                });
                // The daemon takes no apply while the brain sees fewer knobs.
                client.show_hidden_knob();
            }
        }),
    );
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Passed]);
}

#[tokio::test]
async fn a_stop_ends_a_trial_set_aside_like_the_pending_one() {
    // The model cannot be asked, so the error stays untold.
    let co0 = co(0);
    let knobs = [co0.as_str()];
    let env = RealEnv::new(EN, |req: &CompletionRequest| {
        if req.purpose == Purpose::Decision {
            return Err(AiError::Unreachable("down".into()));
        }
        good_model(req)
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let scene = Scene::on(env, hwd, TestMode::IdleOnly, &knobs).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.held_trials = vec![co_trial(TestMode::IdleOnly, &[(&co0, -5)])];
    session.pending_reasons = vec![ConsultReason::ErrorEvent];
    scene.save(&session);
    let h = scene.spawn();
    pass_time(&h, Duration::from_secs(5)).await;
    h.send(Command::Stop).await;
    wait_for(|| scene.env.session().user_stopped).await;
    let stopped = scene.env.session();
    assert!(stopped.held_trials.is_empty());
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::Untested]);
    assert!(
        stopped
            .pending_rejections
            .iter()
            .any(|r| matches!(r, aituner_ai::Rejected::WaitingTrialDropped { .. })),
        "{stopped:?}"
    );
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    scene.away();
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 0);
}

#[tokio::test]
async fn a_new_start_tries_a_trial_that_could_not_be_run_again() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    scene.bench.on_fault(Box::new(|_, run, _| {
        run.load.then(|| RunFault::Error("no bench".into()))
    }));
    scene.away();
    pass_time(&h, 8 * HOUR).await;
    assert_eq!(scene.applies(), 3);
    h.send(Command::Stop).await;
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    wait_for(|| scene.applies() > 3).await;
    h.close().await;
}

// A refusal that lasts and hits the limit trial alone.

/// A model that proposes `answers` in turn and nothing after them, a waiting
/// `PPT 900` and, beside it, a put-off trial of a core for the idle test.
/// Every apply of a limit trial is refused before any write.
async fn refused_beside_a_put_off_trial(answers: Vec<String>) -> (Scene, Arc<AtomicUsize>) {
    let co0 = co(0);
    let knobs = [REAL_PPT, co0.as_str()];
    let mut scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    // A core kept at -5, so that -3 is on the way back and may be tried while
    // the computer is in use.
    keep_real_step(&scene.hwd, &[(&co0, -5)]).await;
    scene.cpu_use = Some(FakeUse::new(&scene.env.clock, |_| Reading::Idle));
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    let mut put_off = co_trial(TestMode::NormalUse, &[(&co0, -3)]);
    put_off.base = [(id(&co0), -5)].into();
    put_off.lacking_cores = Some(vec![0]);
    put_off.lacking_whole = Some(false);
    session.deferred_trial = Some(put_off);
    scene.save(&session);
    let refused = refuse_limit_applies(&scene);
    (scene, refused)
}

/// Every apply of a limit trial, and of no other, is refused before any
/// write. The count of those refused is returned.
fn refuse_limit_applies(scene: &Scene) -> Arc<AtomicUsize> {
    let refused = Arc::new(AtomicUsize::new(0));
    let (client, db) = (Arc::downgrade(&scene.client), scene.env.db.clone());
    let count = refused.clone();
    scene.client.on_call(
        "apply_candidate",
        Box::new(move || {
            let Some(client) = client.upgrade() else {
                return;
            };
            let store = HistoryStore::open(&db).unwrap();
            let session = store.load_session().unwrap().unwrap();
            if session.trial.is_some_and(|t| t.limit_trial) {
                count.fetch_add(1, Ordering::SeqCst);
                client.set_refusing("apply_candidate", not_yet());
            } else {
                client.set_refusing_none("apply_candidate");
            }
        }),
    );
    refused
}

pub(crate) async fn absences(scene: &Scene, h: &crate::support::ExecHarness, count: u32) {
    for _ in 0..count {
        scene.away();
        pass_time(h, 2 * HOUR).await;
        scene.back();
        pass_time(h, HOUR).await;
    }
}

pub(crate) fn error_consults(scene: &Scene) -> usize {
    scene
        .env
        .consults()
        .iter()
        .filter(|c| c.reasons.contains(&ConsultReason::ErrorEvent))
        .count()
}

/// The user comes back as soon as a load of the put-off trial has begun,
/// until `cut` is cleared.
fn cut_every_idle_test(scene: &Scene) -> Arc<AtomicBool> {
    let cut = Arc::new(AtomicBool::new(true));
    let (user, on) = (scene.user.clone(), cut.clone());
    scene.bench.on_fault(Box::new(move |_, run, _| {
        (run.load && on.load(Ordering::SeqCst)).then(|| {
            user.set(Activity::Active);
            RunFault::Cut(Interrupt::UserReturned)
        })
    }));
    cut
}

/// What the model is asked and answers over ten absences: the same value
/// every time, which keeps the trial.
fn the_same_again() -> Vec<String> {
    vec![propose(&[(REAL_PPT, 900)]); 40]
}

#[tokio::test]
async fn a_lasting_refusal_is_not_asked_about_again_while_another_trial_is_put_off() {
    let (scene, refused) = refused_beside_a_put_off_trial(the_same_again()).await;
    let cut = cut_every_idle_test(&scene);
    let h = scene.spawn();
    absences(&scene, &h, 10).await;
    assert_eq!(error_consults(&scene), 2);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    let limit = refused.load(Ordering::SeqCst);
    assert!((10..=13).contains(&limit), "{limit}");
    // The other trial's idle test did run beside it, and was cut.
    let put_off = scene.outcomes(&co(0), -3).len();
    assert!(put_off >= 5, "{put_off}");
    // Once the daemon takes it, it runs.
    cut.store(false, Ordering::SeqCst);
    scene.client.on_call("apply_candidate", Box::new(|| {}));
    scene.client.set_refusing_none("apply_candidate");
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

#[tokio::test]
async fn a_lasting_refusal_is_not_asked_about_again_after_another_trial_passes() {
    let (scene, _) = refused_beside_a_put_off_trial(the_same_again()).await;
    let h = scene.spawn();
    absences(&scene, &h, 10).await;
    h.close().await;
    assert!(scene.passed(&co(0), -3), "{:?}", scene.env.trials());
    assert_eq!(error_consults(&scene), 2);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
}

#[tokio::test]
async fn another_value_in_the_refused_ones_place_is_asked_about_anew() {
    let nothing = decision_json(&[], &[], "wait");
    let answers = vec![
        propose(&[(REAL_PPT, 900)]),
        nothing,
        propose(&[(REAL_PPT, 950)]),
    ];
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], answers).await;
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    refuse_applies(&scene, not_yet(), None);
    absences(&scene, &h, 5).await;
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 950)]));
    assert_eq!(error_consults(&scene), 4);
}

#[tokio::test]
async fn another_value_each_time_does_not_keep_the_asking_going() {
    for at_the_apply in [false, true] {
        let case = format!("at the apply: {at_the_apply}");
        // Every answer to a failure is the other of two values.
        let answers: Vec<_> = (0..60)
            .map(|i| propose(&[(REAL_PPT, if i % 2 == 0 { 900 } else { 950 })]))
            .collect();
        let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], answers).await;
        let h = scene.spawn();
        wait_for(|| scene.waiting().is_some()).await;
        if at_the_apply {
            refuse_applies(&scene, not_yet(), None);
        } else {
            scene.bench.on_fault(Box::new(|_, run, _| {
                run.load.then(|| RunFault::Error("no bench".into()))
            }));
        }
        scene.away();
        pass_time(&h, 8 * HOUR).await;
        scene.back();
        pass_time(&h, HOUR).await;
        absences(&scene, &h, 5).await;
        h.close().await;
        assert_eq!(error_consults(&scene), 4, "{case}");
        assert!(scene.waiting().is_some(), "{case}");
        // From then on the model hears that a trial could not be run when the
        // time comes: once per trial, so with every answer that made another
        // one, and there is one attempt per absence.
        let consults = scene.env.consults();
        let (first, later) = consults.split_first().unwrap();
        assert_eq!(first.waiting_trial_not_run, None, "{case}");
        for consult in later {
            assert!(consult.waiting_trial_not_run.is_some(), "{case}");
        }
        let (at_once, told) = later.split_at(4);
        for consult in at_once {
            assert_eq!(consult.reasons, [ConsultReason::ErrorEvent], "{case}");
        }
        assert!((4..=6).contains(&told.len()), "{case}: {}", told.len());
        for consult in told {
            assert_eq!(consult.reasons, [ConsultReason::Scheduled], "{case}");
        }
        for pair in told.windows(2) {
            assert_ne!(pair[0].waiting_trial, pair[1].waiting_trial, "{case}");
        }

        // Nor does a restart of the brain.
        let h = scene.spawn();
        absences(&scene, &h, 3).await;
        assert_eq!(error_consults(&scene), 4, "{case}");
        // A start by the user does.
        h.send(Command::Stop).await;
        h.send(Command::Start {
            goal: Goal::HighestPerformance,
            test_mode: TestMode::NormalUse,
        })
        .await;
        absences(&scene, &h, 3).await;
        h.close().await;
        assert_eq!(error_consults(&scene), 8, "{case}");
    }
}

/// A waiting `PPT 900` in a session that has asked as often as it may.
async fn waiting_ppt_asked_out() -> (Scene, crate::support::ExecHarness) {
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], Vec::new()).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.limit_break_asks = 4;
    scene.save(&session);
    let h = scene.spawn();
    (scene, h)
}

#[tokio::test]
async fn a_verdict_on_a_limit_trial_lets_a_later_one_ask_again() {
    for wrong in [false, true] {
        let (scene, h) = waiting_ppt_asked_out().await;
        if wrong {
            scene.bench.fault_at(
                0,
                RunFault::Mismatch {
                    count: 1,
                    cpus: Vec::new(),
                },
            );
        }
        scene.away();
        wait_for(|| !scene.outcomes(REAL_PPT, 900).is_empty()).await;
        h.close().await;
        assert_eq!(scene.env.session().limit_break_asks, 0, "wrong: {wrong}");
    }
}

#[tokio::test]
async fn a_verdict_on_another_trial_lets_no_limit_trial_ask_again() {
    let (scene, _) = refused_beside_a_put_off_trial(Vec::new()).await;
    let mut session = scene.env.session();
    session.limit_break_asks = 4;
    scene.save(&session);
    let h = scene.spawn();
    absences(&scene, &h, 5).await;
    h.close().await;
    assert!(scene.passed(&co(0), -3), "{:?}", scene.env.trials());
    assert_eq!(error_consults(&scene), 0);
    assert_eq!(scene.env.session().limit_break_asks, 4);
}

#[tokio::test]
async fn restarts_of_the_brain_do_not_ask_about_a_lasting_refusal_again() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    refuse_applies(&scene, not_yet(), None);
    absences(&scene, &h, 3).await;
    h.close().await;
    for _ in 0..3 {
        scene.back();
        let h = scene.spawn();
        absences(&scene, &h, 2).await;
        h.close().await;
    }
    assert_eq!(error_consults(&scene), 2);
    assert!(scene.applies() >= 9, "{}", scene.applies());
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
}

#[tokio::test]
async fn monitoring_does_not_ask_about_a_lasting_refusal_again() {
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], the_same_again()).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    // Every phase is done.
    session.phase_index = 1;
    session.load_trial = Some(waiting_ppt_trial());
    scene.save(&session);
    refuse_applies(&scene, not_yet(), None);
    let h = scene.spawn();
    absences(&scene, &h, 10).await;
    h.close().await;
    assert_eq!(error_consults(&scene), 2);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert!(scene.applies() >= 10, "{}", scene.applies());
}

#[tokio::test]
async fn a_start_by_the_user_lets_the_refused_trial_ask_again() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    refuse_applies(&scene, not_yet(), None);
    absences(&scene, &h, 3).await;
    assert_eq!(error_consults(&scene), 2);
    h.send(Command::Stop).await;
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    absences(&scene, &h, 3).await;
    h.close().await;
    assert_eq!(error_consults(&scene), 4);
}

#[tokio::test]
async fn an_unwritable_value_beside_a_put_off_trial_is_not_asked_about_for_ever() {
    let (scene, _) = refused_beside_a_put_off_trial(the_same_again()).await;
    scene.client.set_refusing_none("apply_candidate");
    fail_the_write(&scene);
    let _cut = cut_every_idle_test(&scene);
    let h = scene.spawn();
    absences(&scene, &h, 10).await;
    h.close().await;
    assert_eq!(scene.applies(), 3);
    assert_eq!(scene.env.consults().len(), 2);
}

// What a trial starts from.

#[tokio::test]
async fn a_parked_trial_is_judged_from_what_is_kept_when_it_runs() {
    let (co0, co1) = (co(0), co(1));
    let knobs = [co0.as_str(), co1.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    // Decided while -8 was kept; the cores have been put back to 0 since.
    let mut parked = co_trial(TestMode::IdleOnly, &[(&co0, -5), (&co1, -5)]);
    parked.base = [(id(&co0), -8), (id(&co1), -8)].into();
    session.trial = Some(parked);
    scene.save(&session);
    scene.client.hide_knob(&co1);
    scene.bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        },
    );
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert_eq!(scene.applies(), 0);
    scene.client.show_hidden_knob();
    scene.away();
    wait_for(|| !scene.outcomes(&co0, -5).is_empty()).await;
    h.close().await;
    assert_eq!(scene.outcomes(&co0, -5), [TrialOutcome::ComputeMismatch]);
    let failures = scene.env.store().failure_points().unwrap();
    assert_eq!(failures.get(&id(&co0)), Some(&vec![-5]));
}

// A plan revision next to a take-back.

#[tokio::test]
async fn a_revision_that_drops_the_taken_back_knob_is_taken_up() {
    let knobs = [REAL_PPT, REAL_TDC];
    let plain = revision(TestMode::NormalUse, &[REAL_TDC]);
    let new = plain.replace(
        r#""actions":[]"#,
        &format!(r#""actions":[{{"knob":"{REAL_PPT}","value":1000}}]"#),
    );
    assert_ne!(new, plain);
    let (scene, h) = answered(&knobs, vec![propose(&[(REAL_PPT, 900)]), new]).await;
    h.close().await;
    assert_eq!(scene.waiting(), None);
    assert_eq!(phase_knobs(&scene), [vec![id(REAL_TDC)]]);
    let told = &scene.env.consults()[2].rejections;
    assert!(
        !told
            .iter()
            .any(|r| matches!(r, aituner_ai::Rejected::PlanRevision { .. })),
        "{told:?}"
    );
}

#[tokio::test]
async fn a_revision_is_not_held_up_by_values_the_brake_refuses() {
    let knobs = [REAL_PPT, REAL_TDC];
    let plain = revision(TestMode::NormalUse, &[REAL_TDC]);
    let new = plain.replace(
        r#""actions":[]"#,
        &format!(r#""actions":[{{"knob":"{REAL_PPT}","value":900}}]"#),
    );
    assert_ne!(new, plain);
    let scene = Scene::new(TestMode::NormalUse, &knobs, vec![new]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.limit_trials_stopped = true;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    assert_eq!(phase_knobs(&scene), [vec![id(REAL_TDC)]]);
}

#[tokio::test]
async fn a_revision_keeps_a_phase_for_every_value_of_the_new_limit_trial() {
    let knobs = [REAL_PPT, REAL_TDC];
    let plain = revision(TestMode::NormalUse, &[REAL_TDC]);
    // PPT at its kept value goes into the trial with TDC, which moves.
    let new = plain.replace(
        r#""actions":[]"#,
        &format!(
            r#""actions":[{{"knob":"{REAL_PPT}","value":1000}},{{"knob":"{REAL_TDC}","value":900}}]"#
        ),
    );
    assert_ne!(new, plain);
    let scene = Scene::new(TestMode::NormalUse, &knobs, vec![new]).await;
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    assert_eq!(
        scene.waiting_changes(),
        Some(vec![change(REAL_PPT, 1000), change(REAL_TDC, 900)])
    );
    assert_eq!(phase_knobs(&scene), [vec![id(REAL_PPT), id(REAL_TDC)]]);
}

// What the user is told while an error is untold.

#[tokio::test]
async fn the_status_names_the_untold_error_that_holds_the_trial() {
    for (lang, says) in [
        (aituner_ai::Lang::En, "error"),
        (aituner_ai::Lang::Tr, "hata"),
    ] {
        let mut scene = unreachable_model(ConsultReason::ErrorEvent).await;
        scene.env.lang = lang;
        let h = scene.spawn();
        pass_time(&h, HOUR).await;
        h.send(Command::TestNow).await;
        pass_time(&h, HOUR).await;
        let status = h.status.borrow().clone();
        h.close().await;
        let note = status.limit_trial_wait.unwrap();
        assert!(note.contains(says) && !note.contains("idle"), "{note}");
        assert!(!note.contains("boşta"), "{note}");
        assert_ne!(status.waiting, Some(WaitReason::NotIdle));
    }
}
