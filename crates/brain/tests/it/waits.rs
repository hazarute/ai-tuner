//! The brain looks at the kernel log however long it waits, and for whatever.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{BoxFuture, ConsultReason, TrialOutcome};
use aituner_brain::{ActivitySource, AwakeLock, Clock};
use aituner_platform::{Activity, PlatformError};
use aituner_schema::TestMode;

use crate::chains::monitoring;
use crate::executor::START_MS;
use crate::late_errors::{deeper_trial, machine_check};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::recheck::BrokenAwake;

const MINUTE: Duration = Duration::from_secs(60);

/// Plays `d` with the user as they are. The time also goes on where the brain
/// waits for nothing but them.
async fn stays(scene: &Scene, d: Duration) {
    let h = scene.spawn();
    let end = h.clock.now_unix_ms() + u64::try_from(d.as_millis()).unwrap();
    while h.clock.now_unix_ms() < end && !h.task.is_finished() {
        if scene.user.is_waited_for(&*h.clock).await {
            h.clock.advance(MINUTE);
        }
    }
    h.close().await;
}

/// Core 0 raises a corrected error soon after the brain began.
fn raises_an_error(scene: &Scene) {
    let at = scene.env.clock.now_unix_ms() + 1;
    scene.bench.push_error(machine_check(at, 0));
}

/// What a machine check of core 0, kept at -5, came to.
async fn assert_stepped_back_once(scene: &Scene, case: &str) {
    let core = co(0);
    assert_eq!(scene.lkg(&core).await, -4, "{case}");
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce], "{case}");
}

fn reasons(scene: &Scene) -> Vec<ConsultReason> {
    let consults = scene.env.consults().into_iter();
    consults.flat_map(|c| c.reasons).collect()
}

/// The user works on, and the trial of a deeper value waits for them to leave.
#[tokio::test]
async fn an_error_while_a_trial_waits_for_the_user_is_stepped_back_at_once() {
    use ConsultReason::{ErrorEvent, Monitoring};
    for (phase, told) in [(0, ErrorEvent), (1, Monitoring)] {
        let scene = deeper_trial(TestMode::IdleOnly).await;
        let mut session = scene.env.session();
        session.phase_index = phase;
        scene.save(&session);
        raises_an_error(&scene);
        stays(&scene, 15 * MINUTE).await;
        let case = format!("phase {phase}");
        assert_stepped_back_once(&scene, &case).await;
        // The model hears of it once, before the trial is made.
        let told_of = reasons(&scene).iter().filter(|r| **r == told).count();
        assert_eq!(told_of, 1, "{case}: {:?}", reasons(&scene));
        assert_eq!(scene.env.session().trial, None, "{case}");
        assert!(scene.bench.runs().iter().all(|r| !r.load), "{case}");
    }
}

/// The looks are no more frequent than asked for, and the trial stays.
#[tokio::test]
async fn a_trial_waits_for_the_user_through_the_looks_at_the_log() {
    for unreadable in [false, true] {
        let mut scene = deeper_trial(TestMode::IdleOnly).await;
        scene.looks = Some(10 * MINUTE);
        let looks = Arc::new(Mutex::new(Vec::new()));
        let (seen, clock) = (looks.clone(), scene.env.clock.clone());
        scene.bench.on_log(Box::new(move |_| {
            seen.lock().unwrap().push(clock.now_unix_ms());
            unreadable
        }));
        let before = scene.env.session().trial;
        stays(&scene, 4 * HOUR).await;
        let looks = looks.lock().unwrap().clone();
        assert!(looks.len() >= 20, "{unreadable}: {looks:?}");
        let apart = looks.windows(2).map(|w| w[1] - w[0]).min().unwrap();
        // The model asked for five minutes.
        assert!(apart >= 5 * 60_000, "{unreadable}: {looks:?}");
        assert_eq!(scene.env.session().trial, before, "{unreadable}");
        assert_eq!(reasons(&scene), [], "{unreadable}");
        scene.bench.on_log(Box::new(|_| false));
        scene.away();
        stays(&scene, HOUR).await;
        assert!(scene.passed(&co(0), -10), "{unreadable}");
    }
}

/// Nobody can tell when the user is away, so the trial waits for good.
#[tokio::test]
async fn an_error_is_seen_where_no_trial_can_be_made() {
    let mut scene = deeper_trial(TestMode::IdleOnly).await;
    scene.gate = false;
    raises_an_error(&scene);
    stays(&scene, 15 * MINUTE).await;
    assert_stepped_back_once(&scene, "no idle gate").await;
}

/// A new goal took the plan, and what an earlier one kept is still on.
#[tokio::test]
async fn an_error_is_seen_while_there_is_no_plan() {
    for examined in [false, true] {
        let scene = monitoring(&[(0, -5)], |s| {
            s.plan = None;
            s.phase_index = 0;
        })
        .await;
        scene.back();
        if examined {
            // The baseline waits for the user to leave.
            let sql = rusqlite::Connection::open(&scene.env.db).unwrap();
            sql.execute_batch("DELETE FROM baseline;").unwrap();
        } else {
            let store = scene.env.store();
            let at = START_MS + 1;
            store
                .record_qualification("openrouter", "model", false, true, "no", at)
                .unwrap();
        }
        raises_an_error(&scene);
        stays(&scene, 15 * MINUTE).await;
        assert_stepped_back_once(&scene, &format!("examined {examined}")).await;
        assert_eq!(scene.env.provider.requests().len(), 0, "{examined}");
    }
}

/// A system that never answers the request to stay awake.
pub(crate) struct SilentAwake;

impl AwakeLock for SilentAwake {
    fn acquire<'a>(&'a self, _why: &'a str) -> BoxFuture<'a, Result<Box<dyn Send>, PlatformError>> {
        Box::pin(std::future::pending())
    }
}

/// The user is away and the test cannot begin, as the computer may go to sleep
/// under it. That goes on for good.
#[tokio::test]
async fn an_error_is_seen_while_the_computer_cannot_be_kept_awake() {
    let locks: [(&str, Arc<dyn AwakeLock>); 2] = [
        ("refused", Arc::new(BrokenAwake)),
        ("no answer", Arc::new(SilentAwake)),
    ];
    for (answer, lock) in locks {
        for limit_trial in [false, true] {
            let mut scene = deeper_trial(TestMode::IdleOnly).await;
            scene.lock = Some(lock.clone());
            let mut session = scene.env.session();
            // The first look is due, as each try takes real time.
            session.last_consult_ms = 0;
            session.last_look_ms = 0;
            if limit_trial {
                session.trial = None;
                session.load_trial = Some(waiting_ppt_trial());
            }
            scene.save(&session);
            scene.away();
            raises_an_error(&scene);
            let h = scene.spawn();
            let limit = std::time::Instant::now() + Duration::from_secs(20);
            while scene.lkg(&co(0)).await != -4 && std::time::Instant::now() < limit {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            h.close().await;
            let case = format!("{answer}, limit trial {limit_trial}");
            assert_stepped_back_once(&scene, &case).await;
            assert!(scene.bench.runs().iter().all(|r| !r.load), "{case}");
        }
    }
}

/// Lets the brain work until core 0 went back, and no longer than some hours
/// of its own time.
async fn works_on(scene: &Scene) {
    let h = scene.spawn();
    let end = h.clock.now_unix_ms() + 6 * 60 * 60_000;
    while scene.lkg(&co(0)).await != -4 && h.clock.now_unix_ms() < end {
        tokio::time::sleep(Duration::from_millis(2)).await;
        if scene.user.is_waited_for(&*h.clock).await {
            h.clock.advance(MINUTE);
        }
    }
    h.close().await;
}

/// No plan can be asked for, as what it needs cannot be read.
#[tokio::test]
async fn an_error_is_seen_while_the_history_cannot_be_read_for_a_plan() {
    for damage in [
        "UPDATE baseline SET json = 'x';",
        "INSERT INTO trials (at_ms, goal, knob, value, outcome)
            VALUES (1, 'highest_performance', 'cpu.co.core1', -5, 'x');",
    ] {
        let scene = monitoring(&[(0, -5)], |s| {
            s.plan = None;
            s.phase_index = 0;
        })
        .await;
        scene.back();
        let sql = rusqlite::Connection::open(&scene.env.db).unwrap();
        sql.execute_batch(damage).unwrap();
        raises_an_error(&scene);
        works_on(&scene).await;
        assert_eq!(scene.lkg(&co(0)).await, -4, "{damage}");
        assert_eq!(scene.env.provider.requests().len(), 0, "{damage}");
    }
}

/// Says that the user is away, and takes it back as soon as a test begins.
struct ComesAndGoes;

impl ActivitySource for ComesAndGoes {
    fn subscribe(&self) -> tokio::sync::watch::Receiver<Activity> {
        tokio::sync::watch::channel(IDLE).1
    }
}

#[tokio::test]
async fn an_error_is_seen_while_the_user_seems_to_come_and_go() {
    for what in ["core trial", "limit trial", "re-test", "baseline"] {
        let mut scene = deeper_trial(TestMode::IdleOnly).await;
        scene.source = Some(Arc::new(ComesAndGoes));
        let mut session = scene.env.session();
        if what != "core trial" {
            session.trial = None;
        }
        match what {
            "limit trial" => session.load_trial = Some(waiting_ppt_trial()),
            "re-test" => {
                session.phase_index = 1;
                session.co_recheck = true;
            }
            "baseline" => {
                session.plan = None;
                let sql = rusqlite::Connection::open(&scene.env.db).unwrap();
                sql.execute_batch("DELETE FROM baseline;").unwrap();
            }
            _ => {}
        }
        scene.save(&session);
        raises_an_error(&scene);
        works_on(&scene).await;
        assert_stepped_back_once(&scene, what).await;
    }
}

/// Somebody else tries a value: the trial waits, and nothing is written over
/// that. The error is on record at once and the step back is owed.
#[tokio::test]
async fn an_error_is_seen_while_somebody_else_tries_a_value() {
    for limit_trial in [false, true] {
        let scene = deeper_trial(TestMode::IdleOnly).await;
        if limit_trial {
            let mut session = scene.env.session();
            session.trial = None;
            session.load_trial = Some(waiting_ppt_trial());
            scene.save(&session);
        }
        let theirs = [change(&co(1), -3)];
        let now = std::time::Instant::now();
        let mut core = scene.hwd.hwd.lock().await;
        core.apply_candidate(&theirs, now).unwrap();
        drop(core);
        scene.away();
        raises_an_error(&scene);
        let h = scene.spawn();
        let end = h.clock.now_unix_ms() + 6 * 60 * 60_000;
        let on_record = || !scene.outcomes(&co(0), -5).is_empty();
        while !on_record() && h.clock.now_unix_ms() < end {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let case = format!("limit trial {limit_trial}");
        assert_eq!(scene.outcomes(&co(0), -5), [TrialOutcome::Mce], "{case}");
        assert_eq!(scene.lkg(&co(0)).await, -5, "{case}");
        assert_eq!(scene.applies(), 0, "{case}");
        h.close().await;
    }
}
