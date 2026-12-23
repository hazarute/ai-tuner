//! A limit trial that is held because its attempts could not be carried out:
//! the model is told so once, at a consultation of the schedule.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aituner_ai::{
    AiError, CompletionRequest, ConsultContext, ConsultReason, NotRunReason, Purpose, TrialOutcome,
};
use aituner_brain::{Clock, Command, HistoryStore, Interrupt, NotRun, PaceSetting, Session};
use aituner_platform::Activity;
use aituner_schema::{ConsultPace, EventKind, Goal, RevertReason, TestMode};

use crate::executor::good_model;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::limit_slot_ends::{absences, error_consults, not_yet, refuse_applies, trip};
use crate::support::{REAL_PPT, RunFault};

/// The bound on the questions asked at once is spent.
const ASKED_OUT: u32 = 4;

/// `PPT 900` waits in a session that has asked at once as often as it may,
/// with `edit` applied. The model gives `answers` and nothing after them.
async fn asked_out(
    mode: TestMode,
    knobs: &[&str],
    answers: Vec<String>,
    edit: impl FnOnce(&mut Session),
) -> Scene {
    let scene = Scene::new(mode, knobs, answers).await;
    save_asked_out(&scene, knobs, edit).await;
    scene
}

async fn save_asked_out(scene: &Scene, knobs: &[&str], edit: impl FnOnce(&mut Session)) {
    let mut session = scene.session(knobs, ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.limit_break_asks = ASKED_OUT;
    edit(&mut session);
    scene.save(&session);
}

/// Every load fails for want of a bench.
fn fail_every_load(scene: &Scene) {
    scene.bench.on_fault(Box::new(|_, run, _| {
        run.load.then(|| RunFault::Error("no bench".into()))
    }));
}

fn carries_it(consult: &ConsultContext) -> bool {
    consult.waiting_trial_not_run.is_some()
}

/// The consultations that said that the waiting trial could not be run.
fn told_not_run(scene: &Scene) -> Vec<ConsultContext> {
    let mut consults = scene.env.consults();
    consults.retain(carries_it);
    consults
}

fn not_run(scene: &Scene) -> NotRun {
    scene.waiting().map(|t| t.not_run).unwrap_or_default()
}

fn reasons(scene: &Scene) -> Vec<Vec<ConsultReason>> {
    scene
        .env
        .consults()
        .into_iter()
        .map(|c| c.reasons)
        .collect()
}

#[tokio::test]
async fn a_trial_that_cannot_be_run_is_told_once_when_no_question_is_left() {
    let co0 = co(0);
    let alone = [REAL_PPT];
    let another = [REAL_PPT, co0.as_str()];
    for (mode, knobs, most) in [
        (TestMode::IdleOnly, &alone[..], 1),
        (TestMode::IdleOnly, &another[..], 1),
        (TestMode::NormalUse, &alone[..], 1),
        // The other knob is asked about at the user's pace.
        (TestMode::NormalUse, &another[..], 14),
    ] {
        for at_the_apply in [true, false] {
            let case = format!("{mode:?} {} knobs, apply {at_the_apply}", knobs.len());
            let scene = asked_out(mode, knobs, Vec::new(), |_| ()).await;
            let why = if at_the_apply {
                refuse_applies(&scene, not_yet(), None);
                NotRunReason::Refused
            } else {
                fail_every_load(&scene);
                NotRunReason::LoadFailed
            };
            let h = scene.spawn();
            absences(&scene, &h, 10).await;
            h.close().await;
            let told = told_not_run(&scene);
            assert_eq!(told.len(), 1, "{case}: {:?}", reasons(&scene));
            assert_eq!(told[0].waiting_trial_not_run, Some(why), "{case}");
            assert_eq!(told[0].waiting_trial, [change(REAL_PPT, 900)], "{case}");
            assert_eq!(told[0].reasons, [ConsultReason::Scheduled], "{case}");
            assert_eq!(error_consults(&scene), 0, "{case}");
            let asked = scene.env.consults().len();
            assert!((1..=most).contains(&asked), "{case}: {asked}");
            // It keeps its place and one attempt per absence.
            assert_eq!(scene.applies(), 10, "{case}");
            assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
            assert!(not_run(&scene).told, "{case}");
        }
    }
}

#[tokio::test]
async fn an_attempt_that_got_onto_the_hardware_is_told_with_its_own_reason() {
    for why in [NotRunReason::TakenBack, NotRunReason::NotKept] {
        let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |_| ()).await;
        if why == NotRunReason::NotKept {
            scene.client.set_refusing("promote", not_yet());
        } else {
            scene.bench.on_fault(Box::new(|_, run, _| {
                run.load.then_some(RunFault::Cut(Interrupt::HwdReverted))
            }));
        }
        let h = scene.spawn();
        absences(&scene, &h, 5).await;
        h.close().await;
        let told = told_not_run(&scene);
        assert_eq!(told.len(), 1, "{why:?}: {:?}", reasons(&scene));
        assert_eq!(told[0].waiting_trial_not_run, Some(why));
        assert_eq!(scene.env.consults().len(), 1, "{why:?}");
        assert_eq!(scene.applies(), 5, "{why:?}");
    }
}

#[tokio::test]
async fn the_third_attempt_of_a_trial_is_told_at_the_next_scheduled_consultation() {
    for mode in BOTH_MODES {
        let (scene, h) = waiting_ppt(mode).await;
        refuse_applies(&scene, not_yet(), None);
        absences(&scene, &h, 10).await;
        h.close().await;
        assert_eq!(
            reasons(&scene),
            [
                [ConsultReason::PhaseStart],
                [ConsultReason::ErrorEvent],
                [ConsultReason::ErrorEvent],
                [ConsultReason::Scheduled]
            ],
            "{mode:?}"
        );
        assert_eq!(told_not_run(&scene).len(), 1, "{mode:?}");
    }
}

#[tokio::test]
async fn a_model_that_looks_for_a_value_the_service_takes_gets_there() {
    for mode in BOTH_MODES {
        let answers = [900, 950, 900, 950, 900, 800].map(|v| propose(&[(REAL_PPT, v)]));
        let scene = Scene::new(mode, &[REAL_PPT], answers.to_vec()).await;
        let (client, db) = (Arc::downgrade(&scene.client), scene.env.db.clone());
        scene.client.on_call(
            "apply_candidate",
            Box::new(move || {
                let Some(client) = client.upgrade() else {
                    return;
                };
                let store = HistoryStore::open(&db).unwrap();
                let trial = store.load_session().unwrap().unwrap().trial;
                if trial.is_some_and(|t| t.changes == [change(REAL_PPT, 800)]) {
                    client.set_refusing_none("apply_candidate");
                } else {
                    client.set_refusing("apply_candidate", not_yet());
                }
            }),
        );
        let h = scene.spawn();
        absences(&scene, &h, 10).await;
        h.close().await;
        let case = format!("{mode:?}: {:?}", reasons(&scene));
        assert!(scene.passed(REAL_PPT, 800), "{case}");
        assert_eq!(scene.lkg(REAL_PPT).await, 800, "{case}");
        assert_eq!(told_not_run(&scene).len(), 1, "{case}");
        assert_eq!(error_consults(&scene), 4, "{case}");
    }
}

#[tokio::test]
async fn being_told_waits_for_the_users_pace() {
    // The model asked for an hour and has led to nothing three times.
    for (pace, minutes) in [
        (ConsultPace::Frequent, 60),
        (ConsultPace::Gradual, 240),
        (ConsultPace::Rare, 360),
    ] {
        let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |s| {
            s.next_consult_minutes = Some(60);
            s.idle_consults = 3;
        })
        .await;
        PaceSetting::open(scene.env.dir.path()).set(pace).unwrap();
        refuse_applies(&scene, not_yet(), None);
        scene.away();
        let h = scene.spawn();
        pass_time(&h, 8 * HOUR).await;
        h.close().await;
        let told = told_not_run(&scene);
        assert_eq!(told.len(), 1, "{pace:?}: {:?}", reasons(&scene));
        let after = told[0].minutes_since_last_consult;
        assert!((minutes..minutes + 5).contains(&after), "{pace:?}: {after}");
        assert_eq!(scene.env.consults().len(), 1, "{pace:?}");
    }
}

#[tokio::test]
async fn a_restart_of_the_brain_neither_loses_nor_repeats_what_is_told() {
    let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |s| {
        s.next_consult_minutes = Some(120);
    })
    .await;
    refuse_applies(&scene, not_yet(), None);
    scene.away();
    let h = scene.spawn();
    wait_for(|| not_run(&scene).why.is_some()).await;
    h.close().await;
    assert_eq!(scene.env.consults().len(), 0);
    let h = scene.spawn();
    pass_time(&h, 3 * HOUR).await;
    h.close().await;
    assert_eq!(told_not_run(&scene).len(), 1);
    for _ in 0..3 {
        scene.back();
        let h = scene.spawn();
        absences(&scene, &h, 2).await;
        h.close().await;
    }
    assert_eq!(told_not_run(&scene).len(), 1, "{:?}", reasons(&scene));
    assert_eq!(scene.env.consults().len(), 1);
    assert!(scene.applies() >= 6, "{}", scene.applies());
}

#[tokio::test]
async fn a_model_that_answers_with_the_same_values_is_not_told_again() {
    let answers = vec![propose(&[(REAL_PPT, 900)]); 20];
    let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], answers, |_| ()).await;
    refuse_applies(&scene, not_yet(), None);
    let h = scene.spawn();
    absences(&scene, &h, 10).await;
    h.close().await;
    assert_eq!(told_not_run(&scene).len(), 1, "{:?}", reasons(&scene));
    assert_eq!(scene.env.consults().len(), 1);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert_eq!(scene.applies(), 10);
}

#[tokio::test]
async fn a_trial_that_has_run_since_only_waits_again() {
    // The model cannot be asked for as long as the fault lasts.
    let (scene, model) = asked_out_and_unreachable().await;
    refuse_applies(&scene, not_yet(), None);
    let h = scene.spawn();
    absences(&scene, &h, 1).await;
    assert_eq!(not_run(&scene).why, Some(NotRunReason::Refused));
    // The daemon takes the values, and the user cuts the run.
    scene.client.set_refusing_none("apply_candidate");
    let user = scene.user.clone();
    cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), move || {
        user.set(Activity::Active)
    });
    scene.away();
    wait_for(|| scene.outcomes(REAL_PPT, 900) == [TrialOutcome::Interrupted]).await;
    wait_for(|| scene.waiting().is_some()).await;
    assert_eq!(not_run(&scene), NotRun::default());
    // The consultation that was due is made, and none while it merely waits.
    model.down.store(false, Ordering::SeqCst);
    pass_time(&h, 24 * HOUR).await;
    let told = |model: &Model| -> Vec<bool> {
        let answered = model.answered.lock().unwrap();
        answered.iter().map(carries_it).collect()
    };
    assert_eq!(told(&model), [false]);
    // Held once more, it is told: the model has not heard of it yet.
    scene.client.set_refusing("apply_candidate", not_yet());
    absences(&scene, &h, 5).await;
    h.close().await;
    assert_eq!(told(&model), [false, true]);
}

#[tokio::test]
async fn a_start_by_the_user_has_it_told_anew() {
    let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |_| ()).await;
    refuse_applies(&scene, not_yet(), None);
    let h = scene.spawn();
    absences(&scene, &h, 3).await;
    assert_eq!(told_not_run(&scene).len(), 1, "{:?}", reasons(&scene));
    h.send(Command::Stop).await;
    wait_for(|| scene.env.session().user_stopped).await;
    h.send(Command::Start {
        goal: Goal::PushLimits,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    wait_for(|| !scene.env.session().user_stopped).await;
    assert_eq!(not_run(&scene), NotRun::default());
    absences(&scene, &h, 5).await;
    h.close().await;
    // Asked at once twice, and held after that.
    assert_eq!(error_consults(&scene), 2, "{:?}", reasons(&scene));
    assert_eq!(told_not_run(&scene).len(), 2, "{:?}", reasons(&scene));
}

#[tokio::test]
async fn it_is_told_once_while_monitoring_where_the_model_asked_for_a_time() {
    for mode in BOTH_MODES {
        let scene = asked_out(mode, &[REAL_PPT], Vec::new(), |s| {
            s.phase_index = 1;
            s.next_consult_minutes = Some(30);
        })
        .await;
        refuse_applies(&scene, not_yet(), None);
        let h = scene.spawn();
        absences(&scene, &h, 5).await;
        h.close().await;
        let told = told_not_run(&scene);
        assert_eq!(told.len(), 1, "{mode:?}: {:?}", reasons(&scene));
        assert_eq!(told[0].reasons, [ConsultReason::Scheduled], "{mode:?}");
        assert_eq!(error_consults(&scene), 0, "{mode:?}");
    }
}

#[tokio::test]
async fn it_is_told_once_where_nobody_can_tell_who_is_away() {
    // In idle-only mode such a computer has the model asked nothing at all.
    for (mode, told) in [(TestMode::NormalUse, 1), (TestMode::IdleOnly, 0)] {
        let mut scene = asked_out(mode, &[REAL_PPT], Vec::new(), |_| ()).await;
        scene.gate = false;
        refuse_applies(&scene, not_yet(), None);
        let h = scene.spawn();
        pass_time(&h, 8 * HOUR).await;
        assert_eq!(scene.env.consults().len(), 0, "{mode:?}");
        for attempt in 1..=3 {
            h.send(Command::TestNow).await;
            wait_for(|| scene.applies() >= attempt).await;
            pass_time(&h, 8 * HOUR).await;
            assert_eq!(scene.applies(), attempt, "{mode:?}");
        }
        h.close().await;
        assert_eq!(told_not_run(&scene).len(), told, "{mode:?}");
        assert_eq!(scene.env.consults().len(), told, "{mode:?}");
    }
}

/// A model that can be made unreachable.
struct Model {
    down: Arc<AtomicBool>,
    /// The consultations it answered.
    answered: Arc<Mutex<Vec<ConsultContext>>>,
}

/// [`asked_out`] in idle-only mode with a model that cannot be reached yet.
async fn asked_out_and_unreachable() -> (Scene, Model) {
    let model = Model {
        down: Arc::new(AtomicBool::new(true)),
        answered: Arc::default(),
    };
    let (down, answered) = (model.down.clone(), model.answered.clone());
    let env = RealEnv::new(EN, move |req: &CompletionRequest| {
        if req.purpose != Purpose::Decision {
            return good_model(req);
        }
        if down.load(Ordering::SeqCst) {
            return Err(AiError::Unreachable("down".into()));
        }
        answered.lock().unwrap().push(embedded(req));
        Ok(decision_json(&[], &[], "wait"))
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::PushLimits).await;
    let knobs = [REAL_PPT];
    let scene = Scene::on(env, hwd, TestMode::IdleOnly, &knobs).await;
    save_asked_out(&scene, &knobs, |_| ()).await;
    (scene, model)
}

#[tokio::test]
async fn it_counts_as_told_only_once_the_model_has_answered() {
    let (scene, model) = asked_out_and_unreachable().await;
    refuse_applies(&scene, not_yet(), None);
    let h = scene.spawn();
    absences(&scene, &h, 3).await;
    assert!(!told_not_run(&scene).is_empty(), "it was tried to be told");
    let untold = NotRun {
        why: Some(NotRunReason::Refused),
        told: false,
    };
    assert_eq!(not_run(&scene), untold);
    // One attempt per absence, also while the model cannot be asked.
    assert_eq!(scene.applies(), 3);
    model.down.store(false, Ordering::SeqCst);
    absences(&scene, &h, 5).await;
    h.close().await;
    let answered = model.answered.lock().unwrap();
    assert_eq!(answered.len(), 1);
    assert!(carries_it(&answered[0]));
}

// What the user is told of it.

#[tokio::test]
async fn the_status_of_a_held_trial_is_true_after_its_first_attempt() {
    use aituner_ai::Lang;
    for (lang, says, not) in [
        (Lang::En, "could not be run", "in a row"),
        (Lang::Tr, "yapılamadı", "art arda"),
    ] {
        let mut scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |_| ()).await;
        scene.env.lang = lang;
        refuse_applies(&scene, not_yet(), None);
        scene.away();
        let h = scene.spawn();
        pass_time(&h, HOUR).await;
        let note = h.status.borrow().limit_trial_wait.clone().unwrap();
        h.close().await;
        assert_eq!(scene.applies(), 1);
        assert!(note.contains(says) && !note.contains(not), "{note}");
    }
}

// Any verdict of a limit trial gives the questions back.

/// The first load does `act` and goes on.
fn at_the_first_load(scene: &Scene, mut act: impl FnMut() + Send + 'static) {
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            act();
        }
    }));
}

async fn assert_judged(scene: &Scene, outcome: TrialOutcome) {
    wait_for(|| scene.outcomes(REAL_PPT, 900).contains(&outcome)).await;
    wait_for(|| scene.waiting().is_none() && scene.env.session().trial.is_none()).await;
    assert_eq!(scene.env.session().limit_break_asks, 0, "{outcome:?}");
}

#[tokio::test]
async fn a_thermal_trip_in_the_run_of_a_limit_trial_gives_the_questions_back() {
    let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |_| ()).await;
    let (client, core) = (scene.client.clone(), scene.hwd.hwd.clone());
    at_the_first_load(&scene, move || {
        client.inject_event(trip());
        // As the daemon does over a trip.
        let mut core = core.try_lock().unwrap();
        core.revert_to_lkg(RevertReason::Thermal).unwrap();
    });
    scene.away();
    let h = scene.spawn();
    assert_judged(&scene, TrialOutcome::Thermal).await;
    h.close().await;
}

#[tokio::test]
async fn a_thermal_trip_read_after_a_restart_gives_the_questions_back() {
    // With the mark of the attempt in the session, and without one.
    for marked in [true, false] {
        let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |_| ()).await;
        let mut session = scene.env.session();
        let mut on = session.load_trial.take().unwrap();
        on.candidate_id = Some("before".into());
        on.applied_ms = Some(scene.env.clock.now_unix_ms());
        on.apply_unconfirmed = true;
        session.trial = Some(on);
        session.limit_attempt_after = session.last_event_seq.filter(|_| marked);
        scene.save(&session);
        scene.client.inject_event(trip());
        let h = scene.spawn();
        assert_judged(&scene, TrialOutcome::Thermal).await;
        h.close().await;
    }
}

#[tokio::test]
async fn a_crash_of_a_limit_trial_gives_the_questions_back() {
    let scene = asked_out(TestMode::IdleOnly, &[REAL_PPT], Vec::new(), |_| ()).await;
    scene.bench.fault_at(0, RunFault::Crash);
    scene.away();
    let h = scene.spawn();
    run_until_crash(h).await;
    scene.client.inject_event(EventKind::CandidateCrashed {
        values: Default::default(),
    });
    scene.back();
    let h = scene.spawn();
    assert_judged(&scene, TrialOutcome::Crashed).await;
    h.close().await;
}
