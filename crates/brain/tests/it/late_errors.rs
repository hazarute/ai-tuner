//! Hardware errors that the kernel logs later than they were raised: those a
//! crash left behind, logged in the next boot, and corrected ones, which it
//! only finds when it next looks.

use std::sync::Mutex;
use std::time::Duration;

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_brain::{Clock, Command, ExecOutcome, PendingTrial, Session};
use aituner_platform::{Activity, KernelError};
use aituner_platform_linux::parse_journal_json;
use aituner_schema::{Goal, TestMode};

use crate::chains::{hours, monitoring, waiting_beside_a_core};
use crate::executor::cores;
use crate::killed::{due, starts_again, with_daemon};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_BOOST, REAL_PPT, RunFault};

/// A corrected machine check of `cpu` as Linux 7.4 prints it for an AMD
/// processor of family 1Ah (`drivers/edac/mce_amd.c`), logged at `at_ms`.
pub(crate) fn machine_check(at_ms: u64, cpu: u32) -> KernelError {
    let lines = [
        "mce: [Hardware Error]: Machine check events logged".to_owned(),
        "[Hardware Error]: Corrected error, no action required.".to_owned(),
        format!(
            "[Hardware Error]: CPU:{cpu} (1a:44:0) MC5_STATUS[-|CE|MiscV|AddrV|-|TCC|SyndV|CECC|-|-|-]: 0x9c2040000001010b"
        ),
        "[Hardware Error]: Execution Unit Ext. Error Code: 1".to_owned(),
    ];
    let micros = (at_ms * 1000).to_string();
    let line = |message: &String| {
        serde_json::json!({"__REALTIME_TIMESTAMP": micros, "MESSAGE": message}).to_string()
    };
    let journal: Vec<String> = lines.iter().map(line).collect();
    let mut errors = parse_journal_json(&journal.join("\n"));
    assert_eq!(errors.len(), 1);
    errors.remove(0)
}

/// Core 0 is kept at -5 and a trial of it at -10 waits for the user to leave.
pub(crate) async fn deeper_trial(mode: TestMode) -> Scene {
    let core = co(0);
    let scene = Scene::new(mode, &[&core], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(&core, -5)]).await;
    let mut session = scene.session(&[&core], ALL_CORE).await;
    session.trial = Some(trial_of_core(-10, -5));
    scene.save(&session);
    scene
}

fn trial_of_core(value: i32, base: i32) -> PendingTrial {
    PendingTrial {
        changes: vec![change(&co(0), value)],
        base: [(id(&co(0)), base)].into(),
        limit_trial: false,
        ..waiting_ppt_trial()
    }
}

fn consults_for(scene: &Scene, reason: ConsultReason) -> usize {
    let consults = scene.env.consults();
    consults
        .iter()
        .filter(|c| c.reasons.contains(&reason))
        .count()
}

/// The brain knows of every value it tried that it is off.
fn all_off(session: &Session) -> bool {
    let cores = session.tried_co.iter().map(|tried| &tried.on);
    let trials = session.trial.iter().chain(&session.load_trial);
    let limits = trials.flat_map(|trial| &trial.progress.on_hardware);
    cores.chain(limits).all(|on| on.to_ms.is_some())
}

/// Lets the user come back half a minute after the first run under load began,
/// and logs an error of core 0 `late` after the values were taken back. An hour
/// later the user is away again.
async fn cut_and_logged_late(scene: &Scene, late: Duration) {
    let mut cut = Some(());
    scene.bench.on_fault(Box::new(move |_, run, _| {
        let first = run.load && cut.take().is_some();
        first.then_some(RunFault::ReturnedAfter(MINUTE / 2))
    }));
    let (bench, clock) = (scene.bench.clone(), scene.env.clock.clone());
    let user = scene.user.clone();
    let once = Mutex::new(Some(()));
    let hook = move || {
        if once.lock().unwrap().take().is_some() {
            let late = u64::try_from(late.as_millis()).unwrap();
            bench.push_error(machine_check(clock.now_unix_ms() + late, 0));
            user.set(Activity::Active);
        }
    };
    scene.client.on_call("revert", Box::new(hook));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.client.count("revert") > 0 && all_off(&scene.env.session())).await;
    // The wait for the user to leave has no end of its own.
    scene.env.clock.advance(HOUR);
    scene.away();
    pass_time(&h, 6 * HOUR).await;
    h.close().await;
}

const MINUTE: Duration = Duration::from_secs(60);

// What a crash left behind.

/// The kernel logs what the crash left early in the new boot, before the
/// daemon notes the crash.
fn leaves_an_error_behind(scene: &Scene) {
    let clock = &scene.env.clock;
    scene
        .bench
        .push_error(machine_check(clock.now_unix_ms() + 1, 0));
    clock.advance(Duration::from_secs(5));
}

#[tokio::test]
async fn an_error_left_over_from_the_crash_of_a_trial_is_not_blamed_on_what_is_kept() {
    let scene = with_daemon(deeper_trial(TestMode::IdleOnly).await, true).await;
    scene.bench.fault_at(0, RunFault::Crash);
    scene.away();
    let ended = run_until_crash(scene.spawn()).await;
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    let scene = starts_again(scene, "boot-1", true).await;
    leaves_an_error_behind(&scene);
    hours(&scene, 6).await;
    let core = co(0);
    assert_eq!(scene.outcomes(&core, -10), [TrialOutcome::Crashed]);
    assert_eq!(scene.outcomes(&core, -5), []);
    assert_eq!(scene.lkg(&core).await, -5);
    assert_eq!(consults_for(&scene, ConsultReason::Crash), 1);
    assert_eq!(consults_for(&scene, ConsultReason::Monitoring), 0);

    // One that is logged later is an error of what is kept.
    let at = scene.env.clock.now_unix_ms() + 1;
    scene.bench.push_error(machine_check(at, 0));
    hours(&scene, 6).await;
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce]);
    assert_eq!(scene.lkg(&core).await, -4);
}

#[tokio::test]
async fn an_error_left_over_from_a_crash_at_the_kept_values_costs_no_second_step() {
    let scene = with_daemon(monitoring(&[(0, -5)], due(false)).await, true).await;
    scene.back();
    hours(&scene, 1).await;
    let scene = starts_again(scene, "boot-1", true).await;
    leaves_an_error_behind(&scene);
    hours(&scene, 6).await;
    let core = co(0);
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Crashed]);
    assert_eq!(scene.outcomes(&core, -4), [TrialOutcome::SteppedBack]);
    assert_eq!(scene.lkg(&core).await, -4);
}

/// A daemon that was killed while the computer went on left no error behind.
#[tokio::test]
async fn an_error_before_a_daemon_was_killed_stays_an_error_of_what_is_kept() {
    let scene = with_daemon(monitoring(&[(0, -5)], |_| ()).await, true).await;
    scene.back();
    hours(&scene, 1).await;
    let at = scene.env.clock.now_unix_ms() + 1;
    scene.bench.push_error(machine_check(at, 0));
    let scene = starts_again(scene, "boot-0", true).await;
    hours(&scene, 6).await;
    assert_eq!(scene.outcomes(&co(0), -5), [TrialOutcome::Mce]);
    assert_eq!(scene.lkg(&co(0)).await, -4);
}

// What the kernel found late.

#[tokio::test]
async fn an_error_found_after_a_core_trial_was_cut_is_the_doing_of_the_trial() {
    let scene = deeper_trial(TestMode::IdleOnly).await;
    cut_and_logged_late(&scene, 2 * MINUTE).await;
    let core = co(0);
    let outcomes = scene.outcomes(&core, -10);
    assert_eq!(outcomes.last(), Some(&TrialOutcome::Mce));
    assert!(!outcomes.contains(&TrialOutcome::Passed));
    assert_eq!(scene.outcomes(&core, -5), []);
    assert_eq!(scene.lkg(&core).await, -5);
}

#[tokio::test]
async fn an_error_found_long_after_a_core_trial_was_cut_is_that_of_the_kept_value() {
    let scene = deeper_trial(TestMode::IdleOnly).await;
    cut_and_logged_late(&scene, 6 * MINUTE).await;
    let core = co(0);
    assert!(!scene.outcomes(&core, -10).contains(&TrialOutcome::Mce));
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce]);
}

/// -10 passes and is kept, and an error logged soon after may be of either.
#[tokio::test]
async fn an_error_soon_after_a_value_was_kept_is_also_that_of_the_kept_value() {
    let core = co(0);
    for (late, both) in [(MINUTE, true), (20 * MINUTE, false)] {
        let scene = deeper_trial(TestMode::IdleOnly).await;
        let h = scene.spawn();
        scene.away();
        wait_for(|| scene.passed(&core, -10)).await;
        h.close().await;
        scene.env.clock.advance(late);
        let mut session = scene.env.session();
        session.trial = Some(trial_of_core(-15, -10));
        session.pending_reasons.clear();
        scene.save(&session);
        let now = scene.env.clock.now_unix_ms();
        let next = scene.bench.runs().len();
        let fault = RunFault::Kernel(machine_check(now + 1000, 0));
        scene.bench.fault_at(next, fault);
        hours(&scene, 1).await;
        assert_eq!(scene.outcomes(&core, -15), [TrialOutcome::Mce], "{both}");
        let kept = scene.outcomes(&core, -10);
        assert_eq!(kept.contains(&TrialOutcome::Mce), both, "{kept:?}");
        assert_eq!(scene.lkg(&core).await, if both { -9 } else { -10 });
    }
}

/// Nor does a value that was just left cost the one after it a step.
#[tokio::test]
async fn an_error_found_after_a_step_back_costs_no_second_step() {
    let scene = monitoring(&[(0, -5)], |_| ()).await;
    let core = co(0);
    let at = scene.env.clock.now_unix_ms() + 1;
    scene.bench.push_error(machine_check(at, 0));
    let h = scene.spawn();
    wait_for(|| {
        scene
            .outcomes(&core, -4)
            .contains(&TrialOutcome::SteppedBack)
    })
    .await;
    let stepped = scene.env.trials().iter().map(|t| t.at_unix_ms).max();
    scene
        .bench
        .push_error(machine_check(stepped.unwrap() + 200_000, 0));
    pass_time(&h, 6 * HOUR).await;
    h.close().await;
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce]);
    assert_eq!(scene.lkg(&core).await, -4);
}

#[tokio::test]
async fn an_error_found_after_a_limit_trial_was_cut_is_the_doing_of_the_trial() {
    let scene = waiting_beside_a_core(Vec::new()).await;
    cut_and_logged_late(&scene, 2 * MINUTE).await;
    let outcomes = scene.outcomes(REAL_PPT, 900);
    assert_eq!(outcomes.last(), Some(&TrialOutcome::Mce));
    assert!(!outcomes.contains(&TrialOutcome::Passed));
}

/// The first minutes at factory show errors of the values kept until then. A
/// core that is kept at factory has none.
#[tokio::test]
async fn an_error_found_as_the_reference_begins_is_that_of_the_kept_value() {
    for (core, kept) in [(0, true), (1, false)] {
        let scene = waiting_beside_a_core(Vec::new()).await;
        let mut session = scene.env.session();
        session.speed.reference = None;
        scene.save(&session);
        let clock = scene.env.clock.clone();
        let cpu = cores()[core].logical_cpus[0];
        let mut once = Some(());
        scene.bench.on_fault(Box::new(move |_, run, _| {
            if !run.load || once.take().is_none() {
                return None;
            }
            let at = clock.now_unix_ms();
            Some(RunFault::Kernel(machine_check(at, cpu)))
        }));
        scene.away();
        hours(&scene, 6).await;
        let outcomes = scene.outcomes(&co(0), -5);
        assert_eq!(outcomes.contains(&TrialOutcome::Mce), kept, "{outcomes:?}");
        let failures = scene.env.session().speed.factory_failures.len();
        assert_eq!(failures, usize::from(!kept));
    }
}

/// The values that raised it are gone with the plan when the user chooses
/// another goal, and are blamed all the same.
#[tokio::test]
async fn an_error_logged_before_the_goal_changes_is_not_lost() {
    for goal in [Goal::HighestPerformance, Goal::CoolQuiet] {
        let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
        let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
        session.load_trial = Some(waiting_ppt_trial());
        scene.save(&session);
        let mut loads = 0;
        let user = scene.user.clone();
        scene.bench.on_fault(Box::new(move |_, run, cpu| {
            loads += u32::from(run.load && cpu.value_of(REAL_PPT) == 900);
            (loads == 4).then(|| {
                user.set(Activity::Active);
                RunFault::ReturnedAfter(MINUTE / 2)
            })
        }));
        scene.away();
        let h = scene.spawn();
        let on = || Some(scene.waiting()?.progress.on_hardware.last()?.from_ms);
        wait_for(|| on().is_some() && all_off(&scene.env.session())).await;
        scene.bench.push_error(machine_check(on().unwrap() + 10, 0));
        let test_mode = TestMode::IdleOnly;
        h.send(Command::Start { goal, test_mode }).await;
        pass_time(&h, 3 * HOUR).await;
        h.close().await;
        let failed = scene.outcomes(REAL_PPT, 900);
        assert!(failed.contains(&TrialOutcome::Mce), "{goal:?}: {failed:?}");
    }
}

/// The same for a trial whose values were still on when the brain ended, and
/// that the user's choice drops before anybody looked.
#[tokio::test]
async fn an_error_of_a_trial_that_a_new_goal_drops_is_its_own() {
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_BOOST], Vec::new()).await;
    let scene = with_daemon(scene, true).await;
    let mut session = scene.session(&[REAL_BOOST], ALL_CORE).await;
    session.heard_in = Some("boot-0".into());
    let now = scene.env.clock.now_unix_ms();
    session.trial = Some(PendingTrial {
        changes: vec![change(REAL_BOOST, 5575)],
        base: [(id(REAL_BOOST), 5550)].into(),
        limit_trial: false,
        applied_ms: Some(now),
        ..waiting_ppt_trial()
    });
    scene.save(&session);
    scene.bench.push_error(machine_check(now, 0));
    let h = scene.spawn();
    h.send(Command::Start {
        goal: Goal::CoolQuiet,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_BOOST, 5575), [TrialOutcome::Mce]);
}

/// Starts the brain and has the user choose `goal` before it has looked at
/// anything.
pub(crate) async fn started_by_the_user(scene: &Scene, goal: Goal) {
    let h = scene.spawn();
    let test_mode = scene.env.session().test_mode;
    h.send(Command::Start { goal, test_mode }).await;
    pass_time(&h, 6 * HOUR).await;
    h.close().await;
}

const GOALS: [Goal; 2] = [Goal::HighestPerformance, Goal::CoolQuiet];

/// The start is taken up before the brain hears of the crash.
#[tokio::test]
async fn a_start_after_a_crash_does_not_blame_what_the_crash_left_behind() {
    for goal in GOALS {
        for stopped in [false, true] {
            let scene = with_daemon(monitoring(&[(0, -5)], |_| ()).await, true).await;
            scene.back();
            hours(&scene, 1).await;
            let mut session = scene.env.session();
            session.user_stopped = stopped;
            scene.save(&session);
            let scene = starts_again(scene, "boot-1", true).await;
            leaves_an_error_behind(&scene);
            started_by_the_user(&scene, goal).await;
            let case = format!("{goal:?}, stopped {stopped}");
            let core = co(0);
            let outcomes = scene.outcomes(&core, -5);
            assert_eq!(outcomes, [TrialOutcome::Crashed], "{case}");
            assert_eq!(scene.lkg(&core).await, -4, "{case}");
        }
    }
}

#[tokio::test]
async fn a_start_after_the_crash_of_a_trial_leaves_the_blame_on_the_trial() {
    for left_behind in [false, true] {
        for goal in GOALS {
            let scene = with_daemon(deeper_trial(TestMode::IdleOnly).await, true).await;
            scene.bench.fault_at(0, RunFault::Crash);
            scene.away();
            run_until_crash(scene.spawn()).await;
            let scene = starts_again(scene, "boot-1", true).await;
            if left_behind {
                leaves_an_error_behind(&scene);
            }
            started_by_the_user(&scene, goal).await;
            let case = format!("{goal:?}, left behind {left_behind}");
            let core = co(0);
            let outcomes = scene.outcomes(&core, -10);
            assert_eq!(outcomes, [TrialOutcome::Crashed], "{case}");
            assert_eq!(scene.outcomes(&core, -5), [], "{case}");
            assert_eq!(scene.lkg(&core).await, -5, "{case}");
        }
    }
}

/// How often the user starts before the brain can hear of the crash.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Starts {
    Once,
    /// The service cannot tell yet what happened. The user takes the choice
    /// back meanwhile, or stops and starts, and the brain is started anew.
    AgainBeforeItIsHeard,
}

/// The computer crashes under the first load and the user chooses `goal`
/// before the brain has heard of it.
async fn chosen_after_the_crash(scene: Scene, goal: Goal, starts: Starts) -> Scene {
    scene.bench.fault_at(0, RunFault::Crash);
    scene.away();
    run_until_crash(scene.spawn()).await;
    let scene = starts_again(scene, "boot-1", true).await;
    if starts == Starts::AgainBeforeItIsHeard {
        let test_mode = scene.env.session().test_mode;
        scene.client.set_failing("events_since", true);
        for commands in [
            vec![Command::Start { goal, test_mode }],
            vec![
                Command::Stop,
                Command::Start {
                    goal: Goal::HighestPerformance,
                    test_mode,
                },
            ],
        ] {
            let h = scene.spawn();
            for command in commands {
                h.send(command).await;
            }
            pass_time(&h, MINUTE).await;
            h.close().await;
        }
        assert!(scene.outcomes(&co(0), -5).is_empty());
        scene.client.set_failing("events_since", false);
    }
    started_by_the_user(&scene, goal).await;
    scene
}

/// A limit trial is blamed with the values kept beside it, and those can only
/// be told while the trial is there.
#[tokio::test]
async fn a_start_after_the_crash_of_a_limit_trial_steps_back_what_was_kept() {
    for starts in [Starts::Once, Starts::AgainBeforeItIsHeard] {
        for goal in GOALS {
            let scene = with_daemon(waiting_beside_a_core(Vec::new()).await, true).await;
            let scene = chosen_after_the_crash(scene, goal, starts).await;
            let case = format!("{goal:?}, {starts:?}");
            let core = co(0);
            let outcomes = scene.outcomes(&core, -5);
            assert_eq!(outcomes, [TrialOutcome::Crashed], "{case}");
            assert_eq!(scene.lkg(&core).await, -2, "{case}");
            let session = scene.env.session();
            assert_eq!(session.limit_failures, 1, "{case}");
            // It was tried for the goal there was then.
            let mut trials = scene.env.trials().into_iter();
            let crashed = trials.find(|t| t.outcome == TrialOutcome::Crashed);
            assert_eq!(crashed.unwrap().goal, Goal::HighestPerformance, "{case}");
            if goal != Goal::HighestPerformance {
                // The plan for the other goal is gone all the same.
                assert_eq!(session.goal, goal, "{case}");
                assert_eq!(session.load_trial, None, "{case}");
                let plan = session.plan.expect("a new plan");
                assert_eq!(plan.goal, goal, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_start_after_the_crash_of_a_core_trial_steps_nothing_else_back() {
    for goal in GOALS {
        let scene = with_daemon(deeper_trial(TestMode::IdleOnly).await, true).await;
        let starts = Starts::AgainBeforeItIsHeard;
        let scene = chosen_after_the_crash(scene, goal, starts).await;
        let core = co(0);
        let outcomes = scene.outcomes(&core, -10);
        assert_eq!(outcomes, [TrialOutcome::Crashed], "{goal:?}");
        assert_eq!(scene.outcomes(&core, -5), [], "{goal:?}");
        assert_eq!(scene.lkg(&core).await, -5, "{goal:?}");
    }
}
