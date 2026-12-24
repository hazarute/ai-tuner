//! A load that ends the brain, the daemon or both each time it is made: the
//! tries are counted over the lives of either, and after three nothing starts
//! it again by itself.

use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{ConsultReason, NotRunReason, TrialOutcome};
use aituner_brain::{BenchRun, Clock, Command, Interrupt};
use aituner_platform::Activity;
use aituner_schema::{Event, EventKind, RevertReason, TestMode};

use crate::chains::{hours, monitoring, waiting_beside_a_core};
use crate::killed::{
    core_trial, due, killed, retest_loads, starts_again, starts_with, tried, with_daemon,
};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_PPT, REAL_TDC, RealHwdOptions, RunFault};

const MINUTE: u64 = 60_000;

/// Who ends in a load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ends {
    Brain,
    Both,
    /// Both, and the daemon is never offered the kept power limit.
    BothWithoutLimit,
}

/// One life of the brain, which begins with the user reported as there for ten
/// minutes. It ends in the first load that `kills`, or in an orderly way after
/// an hour. `true` if it ended in a load.
async fn life(
    scene: Scene,
    ends: Ends,
    mut kills: impl FnMut(&BenchRun) -> bool + Send + 'static,
) -> (Scene, bool) {
    scene.back();
    let h = scene.spawn();
    let brain = h.task.abort_handle();
    scene.bench.on_fault(Box::new(move |_, run, _| {
        let dies = run.load && kills(run);
        if dies {
            brain.abort();
        }
        dies.then_some(RunFault::Cut(Interrupt::UserReturned))
    }));
    let began = h.clock.now_unix_ms();
    // A brain that only waits for the user does not move the time itself.
    let until = |minutes: u64| {
        let (h, end) = (&h, began + minutes * MINUTE);
        let mut last = 0;
        wait_for(move || {
            let now = h.clock.now_unix_ms();
            if std::mem::replace(&mut last, now) == now && !h.task.is_finished() {
                h.clock.advance(Duration::from_secs(60));
            }
            h.task.is_finished() || now > end
        })
    };
    until(10).await;
    scene.away();
    until(60).await;
    let died = h.task.is_finished();
    if !died {
        h.close().await;
    }
    scene.bench.on_fault(Box::new(|_, _, _| None));
    match ends {
        Ends::Both if died => (killed(scene, true).await, true),
        Ends::BothWithoutLimit if died => (without_limit(scene).await, true),
        _ => (scene, died),
    }
}

/// The daemon starts, and is not offered the power limit.
async fn without_limit(scene: Scene) -> Scene {
    let opts = RealHwdOptions {
        boot: Some("boot-0".into()),
        hide_knob: Some(REAL_PPT.into()),
        ..RealHwdOptions::default()
    };
    starts_with(scene, "boot-0", opts).await
}

/// How many of `lives` ended in their first load.
async fn lives(mut scene: Scene, ends: Ends, lives: usize) -> (Scene, usize) {
    let mut deaths = 0;
    for _ in 0..lives {
        let died;
        (scene, died) = life(scene, ends, |_| true).await;
        deaths += usize::from(died);
    }
    (scene, deaths)
}

/// What the daemon reports at each of its starts, whatever the brain made of
/// it before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Report {
    /// A file of its state is damaged. It is not written anew.
    Corrupt,
    /// A value reads back wrong.
    Mismatch,
}

/// The daemon is to make `report` at its next start.
fn reports(scene: &Scene, report: Report) {
    let state = scene.env.dir.path().join("state");
    match report {
        Report::Corrupt => std::fs::write(state.join("failures.json"), "{").unwrap(),
        Report::Mismatch => {
            let core = scene.hwd.hwd.try_lock().expect("the daemon is free");
            let event = Event {
                seq: core.status().last_event_seq + 1,
                at_unix_ms: 0,
                candidate_id: None,
                kind: EventKind::ReadbackMismatch {
                    knob: id(REAL_TDC),
                    wrote: 100,
                    read: 99,
                },
            };
            let log = std::fs::File::options()
                .append(true)
                .open(state.join("events.jsonl"));
            let line = serde_json::to_string(&event).unwrap();
            writeln!(log.unwrap(), "{line}").unwrap();
        }
    }
}

/// How many of twelve lives end in load number `deadly`, both programs with
/// it, where the daemon makes `report` at each start.
async fn lives_with_reports(mut scene: Scene, report: Report, deadly: u32) -> (Scene, usize) {
    let mut deaths = 0;
    for _ in 0..12 {
        reports(&scene, report);
        scene = killed(scene, true).await;
        let mut loads = 0;
        let died;
        (scene, died) = life(scene, Ends::Brain, move |_| {
            loads += 1;
            loads == deadly
        })
        .await;
        deaths += usize::from(died);
    }
    (scene, deaths)
}

/// A report that voids the finished runs has them made again, which is no
/// progress; and the same report is told at once only once.
#[tokio::test]
async fn a_report_at_each_start_does_not_begin_a_count_anew() {
    for report in [Report::Corrupt, Report::Mismatch] {
        for deadly in [1, 2, 3] {
            for retest in [false, true] {
                let case = format!("{report:?}, load {deadly}, re-test {retest}");
                let scene = match retest {
                    true => due_retest().await,
                    false => due_limit_trial().await,
                };
                let (scene, deaths) = lives_with_reports(scene, report, deadly).await;
                assert_eq!(deaths, 3, "{case}");
                // Over the report, and over the re-test that is held.
                let told = usize::from(report == Report::Mismatch) + usize::from(retest);
                assert_eq!(told_at_once(&scene), told, "{case}");
                match (retest, scene.waiting()) {
                    (true, _) => assert!(scene.env.session().co_recheck, "{case}"),
                    (false, trial) => {
                        let why = trial.expect("still waits").not_run.why;
                        assert_eq!(why, Some(NotRunReason::TakenBack), "{case}");
                    }
                }
            }
        }
    }
}

/// A report ends an ordinary trial, and the model proposes it again.
#[tokio::test]
async fn a_trial_that_a_report_ended_is_counted_too() {
    let core = co(2);
    let answers = (0..500).map(|_| propose(&[(core.as_str(), -5)]));
    let scene = Scene::new(TestMode::IdleOnly, &[&core], answers.collect()).await;
    let scene = with_daemon(scene, true).await;
    let (scene, deaths) = lives_with_reports(scene, Report::Mismatch, 1).await;
    assert_eq!(deaths, 3);
    assert_eq!(told_at_once(&scene), 1);
}

/// How often the model was asked over a trial or a test that was cut short.
fn told_at_once(scene: &Scene) -> usize {
    let over = |r: &ConsultReason| {
        use ConsultReason::{Crash, ErrorEvent, Interrupted};
        matches!(r, Crash | ErrorEvent | Interrupted)
    };
    let asked = scene.env.consults();
    let told = asked.iter().filter(|c| c.reasons.iter().any(over));
    told.count()
}

#[tokio::test]
async fn a_retest_that_ends_the_program_each_time_is_held_and_told_once() {
    for ends in [Ends::Brain, Ends::Both] {
        let scene = monitoring(&[(0, -5), (1, -5)], due(false)).await;
        let scene = with_daemon(scene, true).await;
        let (scene, deaths) = lives(scene, ends, 12).await;
        assert_eq!(deaths, 3, "{ends:?}");
        assert_eq!(told_at_once(&scene), 1, "{ends:?}");
        // Neither done nor blamed on a value.
        assert!(scene.env.session().co_recheck, "{ends:?}");
        assert_eq!(scene.lkg(&co(0)).await, -5, "{ends:?}");
        assert_eq!(scene.outcomes(&co(0), -5), [], "{ends:?}");
        // One more try the day after, and it is made once it works.
        let mut scene = scene;
        hours_present(&scene, 24).await;
        let deaths;
        (scene, deaths) = lives(scene, ends, 4).await;
        assert_eq!(deaths, 1, "{ends:?}");
        assert_eq!(told_at_once(&scene), 1, "{ends:?}");
        scene.away();
        hours(&scene, 30).await;
        assert!(!scene.env.session().co_recheck, "{ends:?}");
        assert!(retest_loads(&scene) >= 3 + 1 + 3, "{ends:?}");
    }
}

/// A daemon that is not offered a kept limit reports so at each start, which
/// makes the test of the kept values due anew.
#[tokio::test]
async fn a_limit_reported_away_at_each_start_does_not_begin_the_count_anew() {
    for deadly in [1, 2] {
        let scene = monitoring(&[(0, -5), (1, -5)], due(false)).await;
        keep_real_step(&scene.hwd, &[(REAL_PPT, 900)]).await;
        scene.hwd.hwd.lock().await.shutdown();
        let mut scene = without_limit(scene).await;
        let mut deaths = 0;
        for _ in 0..12 {
            let mut loads = 0;
            let kills = move |_: &BenchRun| {
                loads += 1;
                loads == deadly
            };
            let ended;
            (scene, ended) = life(scene, Ends::BothWithoutLimit, kills).await;
            deaths += usize::from(ended);
        }
        assert_eq!(deaths, 3, "load {deadly}");
        // Nor does one more start of the daemon end the wait.
        scene.hwd.hwd.lock().await.shutdown();
        let scene = without_limit(scene).await;
        let (scene, deaths) = lives(scene, Ends::BothWithoutLimit, 3).await;
        assert_eq!(deaths, 0, "load {deadly}");
        assert_eq!(told_at_once(&scene), 1, "load {deadly}");
        assert!(scene.env.session().co_recheck, "load {deadly}");
    }
}

/// Time passes with the user at the computer.
async fn hours_present(scene: &Scene, count: u32) {
    scene.back();
    hours(scene, count).await;
}

#[tokio::test]
async fn a_limit_trial_that_ends_the_program_each_time_waits_for_the_user() {
    for ends in [Ends::Brain, Ends::Both] {
        let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, true).await;
        let (scene, deaths) = lives(scene, ends, 12).await;
        assert_eq!(deaths, 3, "{ends:?}");
        assert_eq!(scene.applies(), 3, "{ends:?}");
        let trial = scene.waiting().expect("still waits");
        assert!(trial.not_run.held, "{ends:?}");
        assert!(
            !scene
                .outcomes(REAL_PPT, 900)
                .contains(&TrialOutcome::Crashed)
        );
        // The user is seen to come back, and leaves.
        let h = scene.spawn();
        scene.away();
        pass_time(&h, HOUR).await;
        assert_eq!(scene.applies(), 3, "{ends:?}");
        scene.back();
        pass_time(&h, HOUR).await;
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

#[tokio::test]
async fn test_now_runs_a_limit_trial_that_ended_the_program() {
    let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, true).await;
    let (scene, deaths) = lives(scene, Ends::Both, 5).await;
    assert_eq!(deaths, 3);
    scene.back();
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert_eq!(scene.applies(), 3);
    h.send(Command::TestNow).await;
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

/// The same report leaves the runs of a waiting limit trial as they are.
#[tokio::test]
async fn a_limit_trial_beside_a_limit_reported_away_is_held_too() {
    let without = || RealHwdOptions {
        boot: Some("boot-0".into()),
        hide_knob: Some(REAL_TDC.into()),
        ..RealHwdOptions::default()
    };
    for deadly in [1, 2] {
        let scene = waiting_beside_a_core(Vec::new()).await;
        keep_real_step(
            &scene.hwd,
            &[(REAL_TDC, scene.hwd.cpu.value_of(REAL_TDC) - 5)],
        )
        .await;
        scene.hwd.hwd.lock().await.shutdown();
        let mut scene = starts_with(scene, "boot-0", without()).await;
        let mut deaths = 0;
        for _ in 0..12 {
            let mut loads = 0;
            let ended;
            (scene, ended) = life(scene, Ends::Brain, move |_| {
                loads += 1;
                loads == deadly
            })
            .await;
            deaths += usize::from(ended);
            scene = starts_with(scene, "boot-0", without()).await;
        }
        assert_eq!(deaths, 3, "load {deadly}");
    }
}

/// Values of an ordinary trial, of which nothing waits any more.
#[tokio::test]
async fn test_now_lets_values_that_ended_the_program_be_tried_again() {
    let core = co(2);
    let answers = (0..500).map(|_| propose(&[(core.as_str(), -5)]));
    let scene = Scene::new(TestMode::IdleOnly, &[&core], answers.collect()).await;
    let scene = with_daemon(scene, true).await;
    let (scene, deaths) = lives(scene, Ends::Both, 8).await;
    assert_eq!(deaths, 3);
    scene.back();
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert!(scene.env.session().load_deaths.iter().all(|d| d.held));
    h.send(Command::TestNow).await;
    pass_time(&h, HOUR).await;
    assert!(scene.env.session().load_deaths.iter().all(|d| !d.held));
    h.close().await;
}

/// The user was away before, but not since the test they asked for was held.
#[tokio::test]
async fn an_absence_before_the_hold_does_not_release_it() {
    let scene = due_limit_trial().await;
    // Its knob is not offered while the user is away.
    scene.client.hide_knob(REAL_PPT);
    let (client, hwd) = (scene.client.clone(), scene.hwd.hwd.clone());
    let mut starts = 0;
    scene.bench.on_fault(Box::new(move |_, run, _| {
        if run.load
            && let Ok(mut core) = hwd.try_lock()
        {
            starts += 1;
            client.pretend_restarted(&format!("start-{starts}"));
            core.revert_to_lkg(RevertReason::Shutdown).unwrap();
        }
        None
    }));
    scene.away();
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert_eq!(scene.applies(), 0);
    scene.back();
    scene.client.show_hidden_knob();
    h.send(Command::TestNow).await;
    pass_time(&h, 3 * HOUR).await;
    assert_eq!(scene.applies(), 3);
    assert!(scene.env.session().slot_held);
    h.close().await;
    // The hook holds the daemon.
    scene.bench.on_fault(Box::new(|_, _, _| None));
}

/// The reference is measured for the limit trial, which waits meanwhile.
#[tokio::test]
async fn a_reference_that_ends_the_program_each_time_is_not_measured_for_ever() {
    for ends in [Ends::Brain, Ends::Both] {
        let scene = waiting_beside_a_core(Vec::new()).await;
        let mut session = scene.env.session();
        session.speed.reference = None;
        scene.save(&session);
        let scene = with_daemon(scene, true).await;
        let (scene, deaths) = lives(scene, ends, 12).await;
        assert_eq!(deaths, 3, "{ends:?}");
        assert!(scene.waiting().is_some_and(|t| t.not_run.held), "{ends:?}");
        assert_eq!(scene.outcomes(REAL_PPT, 900), [], "{ends:?}");
    }
}

#[tokio::test]
async fn a_core_trial_that_ends_the_program_each_time_is_given_up() {
    for mode in BOTH_MODES {
        for ends in [Ends::Brain, Ends::Both] {
            let case = format!("{mode:?} {ends:?}");
            let scene = with_daemon(core_trial(mode).await, true).await;
            let (scene, deaths) = lives(scene, ends, 12).await;
            assert_eq!(deaths, 3, "{case}");
            assert_eq!(told_at_once(&scene), 1, "{case}");
            let outcomes = scene.outcomes(&co(2), tried(mode));
            assert!(!outcomes.contains(&TrialOutcome::Crashed), "{case}");
            let session = scene.env.session();
            assert!(session.trial.is_none() && session.deferred_trial.is_none());
        }
    }
}

async fn due_retest() -> Scene {
    let scene = monitoring(&[(0, -5), (1, -5)], due(false)).await;
    with_daemon(scene, true).await
}

async fn due_limit_trial() -> Scene {
    with_daemon(waiting_beside_a_core(Vec::new()).await, true).await
}

/// A return of the user is no such end, however often it comes.
#[tokio::test]
async fn a_return_of_the_user_in_a_load_is_not_counted() {
    for retest in [true, false] {
        let scene = match retest {
            true => due_retest().await,
            false => due_limit_trial().await,
        };
        for _ in 0..5 {
            let h = scene.spawn();
            let cut = Arc::new(Mutex::new(false));
            let (seen, user) = (cut.clone(), scene.user.clone());
            let returned = RunFault::Cut(Interrupt::UserReturned);
            cut_first_load(&scene, returned, move || {
                *seen.lock().unwrap() = true;
                user.set(Activity::Active);
            });
            scene.away();
            wait_for(|| *cut.lock().unwrap()).await;
            h.close().await;
        }
        let session = scene.env.session();
        assert!(session.load_deaths.is_empty(), "re-test {retest}");
        assert_eq!(session.co_recheck_hold.deaths, 0, "re-test {retest}");
        scene.away();
        hours(&scene, 12).await;
        match retest {
            true => assert!(!scene.env.session().co_recheck),
            false => assert!(scene.passed(REAL_PPT, 900)),
        }
    }
}

/// Nor is an orderly end of the brain while a load runs.
#[tokio::test]
async fn an_orderly_end_in_a_load_is_not_counted() {
    for retest in [true, false] {
        let scene = match retest {
            true => due_retest().await,
            false => due_limit_trial().await,
        };
        scene.away();
        for _ in 0..5 {
            let (commands, task) = scene.spawn().into_parts();
            let mut commands = Some(commands);
            scene.bench.on_fault(Box::new(move |_, run, _| {
                if run.load {
                    commands.take();
                }
                None
            }));
            wait_for(|| task.is_finished()).await;
        }
        scene.bench.on_fault(Box::new(|_, _, _| None));
        assert!(scene.bench.runs().iter().filter(|r| r.load).count() >= 5);
        let session = scene.env.session();
        assert!(session.load_deaths.is_empty(), "re-test {retest}");
        assert_eq!(session.co_recheck_hold.deaths, 0, "re-test {retest}");
        hours(&scene, 12).await;
        match retest {
            true => assert!(!scene.env.session().co_recheck),
            false => assert!(scene.passed(REAL_PPT, 900)),
        }
    }
}

/// The daemon of the previous version takes its own death for a crash of the
/// computer, and its status tells of no start.
#[tokio::test]
async fn a_load_that_ends_only_a_previous_daemon_is_made_three_times() {
    let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, false).await;
    scene.client.pretend_previous_version();
    scene.client.lose_events(|kind| {
        let reason = RevertReason::Shutdown;
        *kind == EventKind::CandidateReverted { reason }
    });
    let (client, hwd) = (scene.client.clone(), scene.hwd.hwd.clone());
    scene.bench.on_fault(Box::new(move |_, run, _| {
        if run.load
            && let Ok(mut core) = hwd.try_lock()
            && core.status().candidate_active
        {
            core.revert_to_lkg(RevertReason::Shutdown).unwrap();
            client.inject_event(EventKind::CandidateCrashed {
                values: [(id(REAL_PPT), 900)].into(),
            });
        }
        None
    }));
    scene.away();
    hours(&scene, 12).await;
    assert_eq!(scene.applies(), 3);
    assert!(scene.waiting().is_some_and(|t| t.not_run.held));
    scene.bench.on_fault(Box::new(|_, _, _| None));
}

/// An orderly stop of the daemon, which says that it took the candidate back, is
/// no such end either. The daemon of the previous version says so too.
#[tokio::test]
async fn an_orderly_stop_of_the_daemon_in_a_load_is_not_counted() {
    for knows in [true, false] {
        let reference = waiting_beside_a_core(Vec::new()).await;
        let mut session = reference.env.session();
        session.speed.reference = None;
        reference.save(&session);
        for (name, knob, value, scene) in [
            (
                "a limit trial",
                REAL_PPT.to_owned(),
                900,
                waiting_beside_a_core(Vec::new()).await,
            ),
            ("a reference", REAL_PPT.to_owned(), 900, reference),
            (
                "a core trial",
                co(2),
                -5,
                core_trial(TestMode::IdleOnly).await,
            ),
            (
                "an idle test",
                co(2),
                -3,
                core_trial(TestMode::NormalUse).await,
            ),
        ] {
            let case = format!("{name}, knows its boot {knows}");
            let scene = with_daemon(scene, knows).await;
            if !knows {
                scene.client.pretend_previous_version();
            }
            let hwd = scene.hwd.hwd.clone();
            let stops = Arc::new(Mutex::new(0));
            let count = stops.clone();
            scene.bench.on_fault(Box::new(move |_, run, _| {
                let mut stops = count.lock().unwrap();
                if run.load
                    && *stops < 5
                    && let Ok(mut core) = hwd.try_lock()
                    && core.status().candidate_active
                {
                    core.shutdown();
                    *stops += 1;
                }
                None
            }));
            scene.away();
            hours(&scene, 12).await;
            assert_eq!(*stops.lock().unwrap(), 5, "{case}");
            assert!(scene.passed(&knob, value), "{case}");
            assert_eq!(told_at_once(&scene), 0, "{case}");
            // The hook holds the daemon.
            scene.bench.on_fault(Box::new(|_, _, _| None));
        }
    }
}

/// Nor is one of the brain while the daemon cannot be asked about a load that is
/// over.
#[tokio::test]
async fn an_orderly_end_before_the_daemon_answered_is_not_counted() {
    let scene = due_retest().await;
    let client = scene.client.clone();
    scene.bench.on_fault(Box::new(move |_, run, _| {
        client.set_failing("status", run.load);
        None
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.bench.runs().iter().any(|r| r.load)).await;
    pass_time(&h, Duration::from_secs(60)).await;
    h.close().await;
    assert!(scene.env.session().loading.is_some_and(|mark| mark.over));
    scene.bench.on_fault(Box::new(|_, _, _| None));
    scene.client.set_failing("status", false);
    hours_present(&scene, 1).await;
    let session = scene.env.session();
    assert_eq!(session.co_recheck_hold.deaths, 0);
    assert_eq!(session.loading, None);
}

/// Nor is a crash of the computer, which is told by the daemon.
#[tokio::test]
async fn a_crash_of_the_computer_in_a_load_is_not_counted() {
    // Also where the daemon was shut down before, and logged no crash.
    for (unknown, orderly) in [(false, false), (true, false), (false, true)] {
        let scene = due_retest().await;
        let scene = life(scene, Ends::Brain, |_| true).await.0;
        if orderly {
            scene.hwd.hwd.lock().await.shutdown();
        }
        let boot = if unknown { "boot-0" } else { "boot-1" };
        let scene = starts_again(scene, boot, !unknown).await;
        if unknown {
            scene.bench.forget_boot();
        }
        hours_present(&scene, 1).await;
        let session = scene.env.session();
        assert_eq!(session.co_recheck_hold.deaths, 0, "{unknown}");
        assert_eq!(session.loading, None, "{unknown}");
    }
}

/// A core whose load was finished in an idle test is not tested again.
#[tokio::test]
async fn a_core_proven_in_an_idle_test_begins_the_count_anew() {
    let scene = core_trial(TestMode::NormalUse).await;
    let cores = [co(2), co(3)];
    keep_real_step(&scene.hwd, &[(&cores[1], -5)]).await;
    let mut session = scene.env.session();
    session.last_event_seq = Some(scene.hwd.hwd.lock().await.status().last_event_seq);
    let trial = session.deferred_trial.as_mut().unwrap();
    trial.changes.push(change(&cores[1], -3));
    trial.base.insert(id(&cores[1]), -5);
    let knobs = [cores[0].as_str(), cores[1].as_str()];
    session.plan = scene.session(&knobs, ALL_CORE).await.plan;
    scene.save(&session);
    let scene = with_daemon(scene, true).await;
    let (mut scene, deaths) = lives(scene, Ends::Both, 2).await;
    assert_eq!(deaths, 2);
    let mut cpus = Vec::new();
    (scene, _) = life(scene, Ends::Both, move |run| {
        if !cpus.contains(&run.cpu) {
            cpus.push(run.cpu);
        }
        cpus.len() == 2
    })
    .await;
    hours_present(&scene, 1).await;
    let counted: Vec<u32> = scene
        .env
        .session()
        .load_deaths
        .iter()
        .map(|d| d.deaths)
        .collect();
    assert_eq!(counted, [1]);
}

/// The loads of an ordinary trial are made anew at each try, so one that was
/// finished before the deadly one says nothing.
#[tokio::test]
async fn a_core_trial_that_ends_the_program_in_a_later_load_is_given_up_too() {
    let scene = core_trial(TestMode::IdleOnly).await;
    let mut session = scene.env.session();
    let loads = [ALL_CORE, ALL_CORE].join(",");
    let core = co(2);
    session.plan = scene.session(&[&core], &loads).await.plan;
    scene.save(&session);
    let mut scene = with_daemon(scene, true).await;
    let mut deaths = 0;
    for _ in 0..8 {
        let mut loads = 0;
        let ended;
        (scene, ended) = life(scene, Ends::Both, move |_| {
            loads += 1;
            loads == 2
        })
        .await;
        deaths += usize::from(ended);
    }
    assert_eq!(deaths, 3);
}

/// A run that is finished and stored is progress: the count begins anew.
#[tokio::test]
async fn a_newly_finished_run_begins_the_count_anew() {
    for retest in [true, false] {
        let mut scene = match retest {
            true => due_retest().await,
            false => due_limit_trial().await,
        };
        (scene, _) = lives(scene, Ends::Both, 2).await;
        // The one after the first counted run.
        let kills_at = if retest { 2 } else { 3 };
        let mut loads = 0;
        (scene, _) = life(scene, Ends::Both, move |_| {
            loads += 1;
            loads == kills_at
        })
        .await;
        // The next life counts the last one.
        hours_present(&scene, 1).await;
        let session = scene.env.session();
        let deaths = match retest {
            true => session.co_recheck_hold.deaths,
            false => session.load_deaths.iter().map(|d| d.deaths).sum(),
        };
        assert_eq!(deaths, 1, "re-test {retest}");
    }
}

/// The daemon alone ends in each load and is back at once, over orderly ends
/// of the brain: whatever the load is for, it is made three times. What it
/// showed as it took the daemon along is not counted as tested.
#[tokio::test]
async fn a_load_that_ends_only_the_daemon_is_made_three_times() {
    let reference = due_limit_trial().await;
    let mut session = reference.env.session();
    session.speed.reference = None;
    reference.save(&session);
    for (name, scene) in [
        ("a re-test", due_retest().await),
        ("a limit trial", due_limit_trial().await),
        ("a reference", reference),
        ("a core trial", core_trial(TestMode::IdleOnly).await),
        ("an idle test", core_trial(TestMode::NormalUse).await),
    ] {
        let mut scene = with_daemon(scene, true).await;
        let loads = |scene: &Scene| scene.bench.runs().iter().filter(|r| r.load).count();
        for round in 0..6 {
            let (client, hwd) = (scene.client.clone(), scene.hwd.hwd.clone());
            let mut starts = 0;
            (scene, _) = life(scene, Ends::Brain, move |_| {
                starts += 1;
                client.pretend_restarted(&format!("start-{round}-{starts}"));
                if let Ok(mut core) = hwd.try_lock()
                    && core.status().candidate_active
                {
                    core.revert_to_lkg(RevertReason::Shutdown).unwrap();
                }
                false
            })
            .await;
        }
        assert_eq!(loads(&scene), 3, "{name}");
        assert_eq!(scene.env.session().co_recheck, name == "a re-test");
        assert!(told_at_once(&scene) <= 1, "{name}");
    }
}

/// A model that proposes the same value again and again gets it tried no more
/// once it ended the program three times.
#[tokio::test]
async fn values_that_ended_the_program_are_not_tried_again_when_proposed_anew() {
    let core = co(2);
    let again = || propose(&[(core.as_str(), -5)]);
    let answers = (0..500).map(|_| again()).collect();
    let mut scene = Scene::new(TestMode::IdleOnly, &[&core], answers).await;
    scene = with_daemon(scene, true).await;
    let deaths;
    (scene, deaths) = lives(scene, Ends::Both, 12).await;
    assert_eq!(deaths, 3);
    let asked = scene.env.consults().len();
    assert!(asked >= 4, "{asked}");
    let refused = scene.env.consults();
    let refused = refused.iter().filter(|c| !c.rejections.is_empty());
    assert!(refused.count() > 0);
    // Once the user was seen again it is tried once more, and may pass.
    let h = scene.spawn();
    scene.away();
    pass_time(&h, HOUR).await;
    scene.back();
    pass_time(&h, HOUR).await;
    scene.away();
    wait_for(|| scene.passed(&core, -5)).await;
    h.close().await;
    assert!(scene.env.session().load_deaths.is_empty());
}

/// Nothing would tell that the program ended in a load that is not on record.
#[tokio::test]
async fn no_load_begins_that_could_not_be_noted_first() {
    for retest in [true, false] {
        let scene = match retest {
            true => due_retest().await,
            false => due_limit_trial().await,
        };
        rusqlite::Connection::open(&scene.env.db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_mark BEFORE UPDATE ON session
                 WHEN json_extract(NEW.json, '$.loading') IS NOT NULL
                 BEGIN SELECT RAISE(FAIL, 'test cannot save the mark'); END;",
            )
            .unwrap();
        scene.away();
        hours(&scene, 3).await;
        assert!(scene.bench.runs().iter().all(|run| !run.load), "{retest}");
    }
}
