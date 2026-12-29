//! What a limit trial costs in speed: the measuring runs, the reference at
//! factory values and the verdict against the loss the model accepted.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aituner_ai::{
    ConsultReason, Measured, MetricSummary, NotRunReason, RejectReason, Rejected, TrialOutcome,
    TrialRecord,
};
use aituner_brain::{BenchRun, Clock, Command, ExecOutcome, Interrupt, Session};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{ApiError, EventKind, Goal, PatternKind, Rejection, TestMode};

use crate::executor::START_MS;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{
    ExecHarness, FAN, REAL_BOOST, REAL_BOOST_FACTORY, REAL_CO_CORES, REAL_EDC, REAL_PPT, REAL_TDC,
    REAL_TEMP, RealCpuHandle, RealHwdOptions, RunFault, restart_real_hwd,
};

const FACTORY: i32 = 1000;

/// Every run with a load and the power limit it was made at.
type Loads = Arc<Mutex<Vec<(i32, BenchRun)>>>;

fn note_loads(scene: &Scene) -> Loads {
    let loads = Loads::default();
    let (seen, cpu) = (loads.clone(), scene.hwd.cpu.clone());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load {
            let at = cpu.value_of(REAL_PPT);
            seen.lock().unwrap().push((at, run.clone()));
        }
    }));
    loads
}

/// The runs made at `ppt`: what they load, on which CPU and for how long.
fn runs_at(loads: &Loads, ppt: i32) -> Vec<(PatternKind, Option<u32>, u64)> {
    let loads = loads.lock().unwrap();
    let at = loads.iter().filter(|(limit, _)| *limit == ppt);
    at.map(|(_, run)| (run.kind, run.cpu, run.duration.as_secs()))
        .collect()
}

/// A warm-up, all cores and one core, each as long as a baseline run.
const MEASURING: [(PatternKind, Option<u32>, u64); 3] = [
    (PatternKind::CpuAllCoreHeavy, None, 60),
    (PatternKind::CpuAllCoreHeavy, None, 60),
    (PatternKind::CpuSingleCoreLight, Some(0), 60),
];

#[tokio::test]
async fn the_measuring_runs_come_before_the_patterns_of_the_phase() {
    for mode in BOTH_MODES {
        let answers = vec![propose(&[(REAL_PPT, 900)])];
        let scene = Scene::new(mode, &[REAL_PPT], answers).await;
        let mut session = scene
            .session(&[REAL_PPT], r#"{"kind":"cpu_all_core_heavy","minutes":7}"#)
            .await;
        session.pending_reasons = vec![ConsultReason::PhaseStart];
        scene.save(&session);
        let loads = note_loads(&scene);
        scene.away();
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        let mut expected = MEASURING.to_vec();
        expected.push((PatternKind::CpuAllCoreHeavy, None, 7 * 60));
        assert_eq!(runs_at(&loads, 900), expected, "{mode:?}");
    }
}

#[tokio::test]
async fn a_phase_without_a_load_is_tested_with_the_measuring_runs_alone() {
    for mode in BOTH_MODES {
        let answers = vec![propose(&[(REAL_PPT, 900)])];
        let scene = Scene::new(mode, &[REAL_PPT], answers).await;
        let mut session = scene
            .session(&[REAL_PPT], r#"{"kind":"idle","minutes":7}"#)
            .await;
        session.pending_reasons = vec![ConsultReason::PhaseStart];
        scene.save(&session);
        let loads = note_loads(&scene);
        scene.away();
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        assert_eq!(runs_at(&loads, 900), MEASURING, "{mode:?}");
    }
}

// The reference at factory values.

/// `values` wait as a limit trial in a session that has measured nothing.
async fn waiting(mode: TestMode, values: &[(&str, i32)], answers: Vec<String>) -> Scene {
    let knobs: Vec<&str> = values.iter().map(|(knob, _)| *knob).collect();
    let scene = Scene::new(mode, &knobs, answers).await;
    save_waiting(&scene, values, |_| ()).await;
    scene
}

async fn save_waiting(scene: &Scene, values: &[(&str, i32)], edit: impl FnOnce(&mut Session)) {
    let knobs: Vec<&str> = values.iter().map(|(knob, _)| *knob).collect();
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.speed.reference = None;
    let mut trial = waiting_ppt_trial();
    trial.changes = values.iter().map(|(k, v)| change(k, *v)).collect();
    trial.base.clear();
    for (knob, _) in values {
        trial.base.insert(id(knob), scene.lkg(knob).await);
    }
    session.load_trial = Some(trial);
    edit(&mut session);
    scene.save(&session);
}

/// Every CPU value on the hardware is at factory.
fn at_factory(cpu: &RealCpuHandle) -> bool {
    (0..REAL_CO_CORES).all(|n| cpu.value_of(&co(n)) == 0)
        && cpu.value_of(REAL_BOOST) == REAL_BOOST_FACTORY
        && [REAL_PPT, REAL_TDC, REAL_EDC]
            .iter()
            .all(|knob| cpu.value_of(knob) == FACTORY)
        && cpu.value_of(REAL_TEMP) == 95
}

/// Injects `faults` in turn into the first loads that run at factory values.
fn fault_the_reference(scene: &Scene, faults: Vec<RunFault>) {
    let faults = Mutex::new(VecDeque::from(faults));
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        (run.load && at_factory(cpu))
            .then(|| faults.lock().unwrap().pop_front())
            .flatten()
    }));
}

/// The core of the daemon, from within a hook of the bench.
pub(crate) fn locked(
    hwd: &aituner_hwd::server::Shared,
) -> tokio::sync::MutexGuard<'_, aituner_hwd::core::Hwd> {
    loop {
        if let Ok(core) = hwd.try_lock() {
            return core;
        }
        std::thread::yield_now();
    }
}

fn counted_failures(scene: &Scene) -> Vec<TrialOutcome> {
    scene.env.session().speed.factory_failures
}

fn reasons(scene: &Scene) -> Vec<Vec<ConsultReason>> {
    let consults = scene.env.consults();
    consults.into_iter().map(|c| c.reasons).collect()
}

fn mce(cpu: Option<u32>) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: START_MS + 1000,
        line: "mce".into(),
        cpu,
    }
}

#[tokio::test]
async fn the_speed_is_first_measured_at_factory_values() {
    for mode in BOTH_MODES {
        let scene = waiting(mode, &[(REAL_PPT, 900)], Vec::new()).await;
        let loads = note_loads(&scene);
        scene.away();
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        let made: Vec<i32> = loads.lock().unwrap().iter().map(|(at, _)| *at).collect();
        assert_eq!(made, [1000, 1000, 1000, 900, 900, 900, 900], "{mode:?}");
        assert_eq!(runs_at(&loads, FACTORY), MEASURING, "{mode:?}");
        // It is no trial: only the values of the trial are on record.
        let tried: Vec<_> = scene.env.trials().iter().map(|t| t.value).collect();
        assert_eq!(tried, [900], "{mode:?}");
        // The promote is the trial's, and nothing of the measurement is told.
        assert_eq!(scene.client.count("promote"), 1, "{mode:?}");
        for consult in scene.env.consults() {
            let told = format!("{:?}", consult.events);
            assert!(!told.contains("CandidateReverted"), "{mode:?}: {told}");
        }
        assert_eq!(scene.env.session().speed.reference_run, None, "{mode:?}");
    }
}

#[tokio::test]
async fn kept_values_give_way_to_factory_and_come_back() {
    let core = co(3);
    let kept = [(REAL_PPT, 45), (REAL_BOOST, 5000), (core.as_str(), -5)];
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &kept).await;
    save_waiting(&scene, &[(REAL_PPT, 50)], |_| ()).await;
    // Whether every run before the trial's was made at factory values.
    let seen: Arc<Mutex<Vec<(bool, i32, i32)>>> = Arc::default();
    let (log, cpu) = (seen.clone(), scene.hwd.cpu.clone());
    scene.bench.on_run(Box::new(move |_, _| {
        let now = (
            at_factory(&cpu),
            cpu.value_of(REAL_PPT),
            cpu.value_of("cpu.co.core3"),
        );
        log.lock().unwrap().push(now);
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 50)).await;
    h.close().await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen[..4],
        [
            (true, 1000, 0),
            (true, 1000, 0),
            (true, 1000, 0),
            (false, 50, -5)
        ]
    );
    assert_eq!(scene.lkg(REAL_BOOST).await, 5000);
    assert_eq!(scene.lkg(&core).await, -5);
}

#[tokio::test]
async fn a_curve_optimizer_value_barred_at_factory_gets_the_nearest_allowed_one() {
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
    // A failure at -1 bars everything below 2 on this core.
    let core = co(2);
    {
        let mut hwd = scene.hwd.hwd.lock().await;
        hwd.apply_candidate(&[change(&core, -1)], std::time::Instant::now())
            .unwrap();
        hwd.mark_candidate_failed("test".into()).unwrap();
        hwd.apply_candidate(&[change(&core, 4)], std::time::Instant::now())
            .unwrap();
        hwd.promote_candidate(std::time::Instant::now()).unwrap();
    }
    let low = co(5);
    {
        let mut hwd = scene.hwd.hwd.lock().await;
        hwd.apply_candidate(&[change(&low, -1)], std::time::Instant::now())
            .unwrap();
        hwd.mark_candidate_failed("test".into()).unwrap();
    }
    save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
    let seen: Arc<Mutex<Vec<(i32, i32, i32)>>> = Arc::default();
    let (log, cpu) = (seen.clone(), scene.hwd.cpu.clone());
    scene.bench.on_run(Box::new(move |_, _| {
        let now = (
            cpu.value_of(REAL_PPT),
            cpu.value_of("cpu.co.core2"),
            cpu.value_of("cpu.co.core5"),
        );
        log.lock().unwrap().push(now);
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    // A kept value on the safe side stays; a barred factory value gives way.
    assert_eq!(seen.lock().unwrap()[0], (1000, 4, 2));
}

#[tokio::test]
async fn one_reference_serves_the_trials_of_a_boot() {
    let answers = vec![propose(&[(REAL_PPT, 880)])];
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], answers).await;
    let loads = note_loads(&scene);
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 880)).await;
    h.close().await;
    assert!(scene.passed(REAL_PPT, 900));
    assert_eq!(runs_at(&loads, FACTORY).len(), 3);
}

#[tokio::test]
async fn a_reference_holds_for_its_boot_its_factory_values_and_its_run_length() {
    type Edit = fn(&Scene, &mut Session);
    let cases: [(&str, Edit, usize); 6] = [
        ("still valid", |_, _| (), 0),
        ("another boot", |scene, _| scene.bench.set_boot("boot-1"), 3),
        (
            "another factory value",
            |_, s| {
                let reference = s.speed.reference.as_mut().unwrap();
                reference.factory.insert(id(REAL_PPT), 142);
            },
            3,
        ),
        (
            "a knob that was not offered then",
            |_, s| {
                let reference = s.speed.reference.as_mut().unwrap();
                reference.factory.remove(&id(REAL_BOOST));
            },
            3,
        ),
        (
            "runs of another length",
            |_, s| s.speed.reference.as_mut().unwrap().duration_s = 300,
            3,
        ),
        (
            "loads of an earlier version",
            |_, s| s.workload_version = 1,
            3,
        ),
    ];
    for (case, edit, measured) in cases {
        let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
        scene.away();
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        let known = scene.env.session().speed;
        assert!(known.reference.is_some(), "{case}");
        save_waiting(&scene, &[(REAL_PPT, 880)], |s| {
            s.speed = known;
            edit(&scene, s);
        })
        .await;
        let loads = note_loads(&scene);
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 880)).await;
        h.close().await;
        assert_eq!(runs_at(&loads, FACTORY).len(), measured, "{case}");
    }
}

#[tokio::test]
async fn a_boot_that_cannot_be_told_has_its_reference_measured_for_each_trial() {
    let answers = vec![propose(&[(REAL_PPT, 880)])];
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], answers).await;
    scene.bench.forget_boot();
    let loads = note_loads(&scene);
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 880)).await;
    h.close().await;
    assert_eq!(runs_at(&loads, FACTORY).len(), 6);
}

#[tokio::test]
async fn test_now_measures_the_reference_again() {
    for mode in BOTH_MODES {
        let scene = waiting(mode, &[(REAL_PPT, 900)], Vec::new()).await;
        scene.away();
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        scene.back();
        let known = scene.env.session().speed;
        save_waiting(&scene, &[(REAL_PPT, 880)], |s| s.speed = known.clone()).await;
        let loads = note_loads(&scene);
        let h = scene.spawn();
        wait_for(|| h.status.borrow().trial_waits).await;
        h.send(Command::TestNow).await;
        wait_for(|| scene.passed(REAL_PPT, 880)).await;
        h.close().await;
        let made: Vec<i32> = loads.lock().unwrap().iter().map(|(at, _)| *at).collect();
        assert_eq!(made, [1000, 1000, 1000, 880, 880, 880, 880], "{mode:?}");
        // Measured with the user at the computer, it serves no other trial.
        assert_eq!(scene.env.session().speed.reference, known.reference);
    }
}

// Restarts around the reference.

/// Ends the brain without a word at the first run for which `at` holds.
fn vanish_at(scene: &Scene, at: impl Fn(i32) -> bool + Send + 'static) {
    let gone = AtomicBool::new(false);
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        (run.load && at(cpu.value_of(REAL_PPT)) && !gone.swap(true, Ordering::SeqCst))
            .then_some(RunFault::Crash)
    }));
}

#[tokio::test]
async fn a_brain_that_ends_during_the_reference_takes_it_back_and_measures_again() {
    let core = co(3);
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(REAL_PPT, 45), (core.as_str(), -5)]).await;
    save_waiting(&scene, &[(REAL_PPT, 50)], |_| ()).await;
    let loads = note_loads(&scene);
    vanish_at(&scene, |ppt| ppt == FACTORY);
    scene.away();
    let ended = run_until_crash(scene.spawn()).await;
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    assert!(scene.hwd.hwd.lock().await.status().candidate_active);
    let left = scene.env.session();
    assert!(left.speed.reference_run.is_some());
    assert!(left.trial.is_none() && left.load_trial.is_some());

    // The user is there when it is started again: nothing runs, and the
    // kept values are back.
    scene.back();
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert!(!scene.hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(scene.hwd.cpu.value_of(REAL_PPT), 45);
    assert_eq!(scene.hwd.cpu.value_of(&core), -5);
    assert!(scene.env.trials().is_empty());
    assert_eq!(scene.env.session().speed.reference_run, None);
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 50)).await;
    h.close().await;
    assert_eq!(runs_at(&loads, FACTORY).len(), 1 + 3);
    assert_eq!(scene.lkg(&core).await, -5);
    assert!(counted_failures(&scene).is_empty());
}

#[tokio::test]
async fn a_restart_between_the_reference_and_the_trial_measures_nothing_twice() {
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
    let loads = note_loads(&scene);
    // The user comes back as the first run of the trial begins.
    let (user, once) = (scene.user.clone(), AtomicBool::new(false));
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        (run.load && cpu.value_of(REAL_PPT) == 900 && !once.swap(true, Ordering::SeqCst)).then(
            || {
                user.set(Activity::Active);
                RunFault::Cut(Interrupt::UserReturned)
            },
        )
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| !scene.outcomes(REAL_PPT, 900).is_empty()).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert!(scene.waiting().is_some());
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Interrupted]);
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(runs_at(&loads, FACTORY).len(), 3);
}

// What fails during the reference.

async fn crash_during_the_reference(mut scene: Scene, boot: &str) -> Scene {
    fault_the_reference(&scene, vec![RunFault::Crash]);
    let ended = run_until_crash(scene.spawn()).await;
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    scene.hwd = restart_real_hwd(scene.hwd, scene.env.dir.path(), RealHwdOptions::default()).await;
    scene.bench.set_cpu(scene.hwd.cpu.clone());
    scene.bench.set_boot(boot);
    scene
}

#[tokio::test]
async fn a_crash_during_the_reference_blames_nothing_and_the_second_stops_limit_trials() {
    for lang in [aituner_ai::Lang::En, aituner_ai::Lang::Tr] {
        let core = co(3);
        let env = RealEnv::new(lang, scripted(Vec::new()));
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        let kept = [(REAL_PPT, 45), (REAL_BOOST, 5000), (core.as_str(), -5)];
        keep_real_step(&hwd, &kept).await;
        let scene = Scene::on(env, hwd, TestMode::IdleOnly, &[REAL_PPT]).await;
        save_waiting(&scene, &[(REAL_PPT, 50)], |_| ()).await;
        scene.away();

        let scene = crash_during_the_reference(scene, "boot-1").await;
        fault_the_reference(&scene, Vec::new());
        scene.back();
        let h = scene.spawn();
        wait_for(|| reasons(&scene).contains(&vec![ConsultReason::Crash])).await;
        pass_time(&h, HOUR).await;
        h.close().await;
        assert_eq!(counted_failures(&scene), [TrialOutcome::Crashed]);
        assert_eq!(scene.env.trials(), []);
        let session = scene.env.session();
        assert!(!session.limit_trials_stopped);
        assert_eq!(session.limit_failures, 0);
        assert_eq!(session.limit_crash_streak, 0);
        assert!(session.owed_step_backs.is_empty());
        let waits = scene.waiting().unwrap();
        assert_eq!(waits.changes, [change(REAL_PPT, 50)]);
        assert_eq!(waits.not_run.why, Some(NotRunReason::FailedAtFactory));
        assert_eq!((waits.interruptions, waits.broken_attempts), (0, 0));
        let told = &scene.env.consults()[0];
        assert_eq!(
            told.waiting_trial_not_run,
            Some(NotRunReason::FailedAtFactory)
        );

        scene.away();
        let scene = crash_during_the_reference(scene, "boot-2").await;
        fault_the_reference(&scene, Vec::new());
        let loads = note_loads(&scene);
        let h = scene.spawn();
        wait_for(|| h.status.borrow().limit_trials_stopped).await;
        pass_time(&h, 8 * HOUR).await;
        let text = h.status.borrow().last_explain.clone().unwrap();
        assert!(
            text.contains(match lang {
                aituner_ai::Lang::En => "crashed twice at factory settings",
                aituner_ai::Lang::Tr => "fabrika ayarlarında iki kez çöktü",
            }),
            "{text}"
        );
        h.close().await;
        assert!(loads.lock().unwrap().is_empty());
        assert_eq!(scene.waiting(), None);
        assert_eq!(scene.outcomes(REAL_PPT, 50), [TrialOutcome::Untested]);
        assert_eq!(scene.env.trials().len(), 1);
        // One consultation for each crash, and one on the schedule at most.
        let crashes = reasons(&scene)
            .into_iter()
            .filter(|r| r.contains(&ConsultReason::Crash))
            .count();
        assert_eq!(crashes, 2, "{:?}", reasons(&scene));
        for (knob, value) in kept {
            assert_eq!(scene.lkg(knob).await, value, "{knob}");
            assert_eq!(scene.hwd.cpu.value_of(knob), value, "{knob}");
        }

        // A restart of the brain keeps the stop and its reason; the user's
        // start ends both.
        let h = scene.spawn();
        assert_eq!(h.status.borrow().last_explain.as_ref(), Some(&text));
        h.send(Command::Start {
            goal: Goal::HighestPerformance,
            test_mode: TestMode::IdleOnly,
        })
        .await;
        wait_for(|| !h.status.borrow().limit_trials_stopped).await;
        h.close().await;
        assert!(counted_failures(&scene).is_empty());
        assert_eq!(scene.env.session().speed.stop, None);
    }
}

#[tokio::test]
async fn a_crash_at_factory_is_told_from_one_of_a_stock_computer_too() {
    // Everything is kept at factory: the event of the crash names no value.
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
    scene.away();
    let scene = crash_during_the_reference(scene, "boot-1").await;
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(counted_failures(&scene), [TrialOutcome::Crashed]);
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Passed]);
}

#[tokio::test]
async fn an_unclean_boot_after_the_reference_was_taken_back_is_no_crash_of_it() {
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
    vanish_at(&scene, |ppt| ppt == FACTORY);
    scene.away();
    run_until_crash(scene.spawn()).await;
    // The daemon took it back when the brain fell silent; then the power went.
    scene
        .hwd
        .hwd
        .lock()
        .await
        .revert_to_lkg(aituner_schema::RevertReason::HeartbeatLost)
        .unwrap();
    scene.bench.set_boot("boot-1");
    scene.client.inject_event(EventKind::UncleanBootAtLkg {
        lkg_is_factory: true,
    });
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert!(counted_failures(&scene).is_empty());
}

#[tokio::test]
async fn other_failures_at_factory_count_like_a_crash_and_blame_nothing() {
    let core = co(3);
    for (case, fault, outcome, reason) in [
        (
            "wrong computation",
            RunFault::Mismatch {
                count: 2,
                cpus: vec![3],
            },
            TrialOutcome::ComputeMismatch,
            ConsultReason::ErrorEvent,
        ),
        (
            "crashed load",
            RunFault::LoadCrash(Some(3), Vec::new()),
            TrialOutcome::LoadCrashed,
            ConsultReason::ErrorEvent,
        ),
        (
            "machine check",
            // One of a core kept off factory may be of the kept value still.
            RunFault::Kernel(mce(Some(2))),
            TrialOutcome::Mce,
            ConsultReason::ErrorEvent,
        ),
    ] {
        for twice in [false, true] {
            let case = format!("{case}, twice {twice}");
            let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
            keep_real_step(&scene.hwd, &[(core.as_str(), -5)]).await;
            save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
            let faults = vec![fault.clone(); if twice { 2 } else { 1 }];
            fault_the_reference(&scene, faults);
            scene.away();
            let h = scene.spawn();
            let mut text = None;
            if twice {
                wait_for(|| h.status.borrow().limit_trials_stopped).await;
                pass_time(&h, 8 * HOUR).await;
                text = h.status.borrow().last_explain.clone();
            } else {
                wait_for(|| scene.passed(REAL_PPT, 900)).await;
            }
            h.close().await;
            let count = if twice { 2 } else { 1 };
            assert_eq!(counted_failures(&scene), vec![outcome; count], "{case}");
            let said = reasons(&scene);
            let errors = said.iter().filter(|r| r.contains(&reason)).count();
            assert_eq!(errors, count, "{case}: {said:?}");
            assert_eq!(scene.lkg(&core).await, -5, "{case}");
            assert_eq!(scene.outcomes(&core, -5), [], "{case}");
            let ended = if twice {
                TrialOutcome::Untested
            } else {
                TrialOutcome::Passed
            };
            assert_eq!(scene.outcomes(REAL_PPT, 900), [ended], "{case}");
            if let Some(text) = text {
                assert!(text.contains("at factory settings"), "{case}: {text}");
                assert!(!text.contains("crashed twice"), "{case}: {text}");
            }
        }
    }
}

#[tokio::test]
async fn a_thermal_trip_at_factory_is_none_of_the_waiting_trials() {
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
    let (hwd, once) = (scene.hwd.hwd.clone(), AtomicBool::new(false));
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        if run.load && at_factory(cpu) && !once.swap(true, Ordering::SeqCst) {
            // The daemon looks at the temperature.
            cpu.set_metric("cpu.temp_c", 99.0);
            locked(&hwd).tick(std::time::Instant::now());
            cpu.set_metric("cpu.temp_c", 55.0);
        }
        None
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(counted_failures(&scene), [TrialOutcome::Thermal]);
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Passed]);
    let thermal = reasons(&scene)
        .into_iter()
        .filter(|r| r.contains(&ConsultReason::Thermal))
        .count();
    assert_eq!(thermal, 1);
}

/// Lets `h` run through ten pauses of the user.
async fn pauses(scene: &Scene, h: &ExecHarness) {
    crate::limit_slot_ends::absences(scene, h, 10).await;
}

#[tokio::test]
async fn a_return_of_the_user_during_the_reference_costs_the_trial_nothing() {
    for mode in BOTH_MODES {
        let scene = waiting(mode, &[(REAL_PPT, 900)], Vec::new()).await;
        let cut = Arc::new(AtomicBool::new(true));
        let (user, on) = (scene.user.clone(), cut.clone());
        scene.bench.on_fault(Box::new(move |_, run, cpu| {
            (run.load && at_factory(cpu) && on.load(Ordering::SeqCst)).then(|| {
                user.set(Activity::Active);
                RunFault::Cut(Interrupt::UserReturned)
            })
        }));
        let h = scene.spawn();
        pauses(&scene, &h).await;
        assert!(!scene.hwd.hwd.lock().await.status().candidate_active);
        assert_eq!(scene.applies(), 10, "{mode:?}");
        let waits = scene.waiting().unwrap();
        assert_eq!((waits.interruptions, waits.broken_attempts), (0, 0));
        assert!(scene.env.trials().is_empty(), "{mode:?}");
        assert!(scene.env.consults().is_empty(), "{mode:?}");
        cut.store(false, Ordering::SeqCst);
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

#[tokio::test]
async fn a_stop_during_the_reference_takes_it_back_and_the_trial_waits() {
    let core = co(3);
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(REAL_PPT, 45), (core.as_str(), -5)]).await;
    save_waiting(&scene, &[(REAL_PPT, 50)], |_| ()).await;
    scene.away();
    let h = scene.spawn();
    let (commands, cpu) = (h.commands.clone(), scene.hwd.cpu.clone());
    let stopped_at_factory = Arc::new(Mutex::new(None));
    let seen = stopped_at_factory.clone();
    scene.bench.on_run(Box::new(move |_, run| {
        let mut seen = seen.lock().unwrap();
        if run.load && seen.is_none() {
            *seen = Some(at_factory(&cpu));
            commands.try_send(Command::Stop).unwrap();
        }
    }));
    wait_for(|| scene.env.session().user_stopped && !h.status.borrow().trial_waits).await;
    wait_for(|| scene.hwd.cpu.value_of(REAL_PPT) == 45).await;
    scene.bench.on_run(Box::new(|_, _| ()));
    h.close().await;
    assert!(!scene.hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(scene.hwd.cpu.value_of(&core), -5);
    assert_eq!(*stopped_at_factory.lock().unwrap(), Some(true));
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 50)]));
    assert_eq!(scene.env.session().speed.reference_run, None);
    assert!(scene.env.trials().is_empty());
}

#[tokio::test]
async fn a_reference_that_cannot_be_measured_is_a_broken_attempt() {
    type Break = fn(&Scene);
    let cases: [(&str, Break, NotRunReason); 4] = [
        (
            "refused",
            |scene| {
                let error = ApiError::hardware("not yet");
                scene.client.set_refusing("apply_candidate", error);
            },
            NotRunReason::Refused,
        ),
        (
            "no load",
            |scene| {
                scene.bench.on_fault(Box::new(|_, run, _| {
                    run.load.then(|| RunFault::Error("no bench".into()))
                }));
            },
            NotRunReason::LoadFailed,
        ),
        (
            "no log",
            |scene| {
                // Readable until the reference has run.
                let runs = scene.bench.clone();
                let ran = Arc::new(AtomicBool::new(false));
                let seen = ran.clone();
                runs.on_run(Box::new(move |_, _| seen.store(true, Ordering::SeqCst)));
                scene
                    .bench
                    .on_log(Box::new(move |_| ran.load(Ordering::SeqCst)));
            },
            NotRunReason::LogUnreadable,
        ),
        (
            "taken back",
            |scene| {
                let hwd = scene.hwd.hwd.clone();
                scene.bench.on_fault(Box::new(move |_, run, _| {
                    if run.load {
                        let _ =
                            locked(&hwd).revert_to_lkg(aituner_schema::RevertReason::HeartbeatLost);
                    }
                    None
                }));
            },
            NotRunReason::TakenBack,
        ),
    ];
    for (case, broken, why) in cases {
        let core = co(3);
        let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
        keep_real_step(&scene.hwd, &[(core.as_str(), -5)]).await;
        save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
        broken(&scene);
        let h = scene.spawn();
        pauses(&scene, &h).await;
        h.close().await;
        let waits = scene.waiting().expect(case);
        assert_eq!(waits.not_run.why, Some(why), "{case}");
        assert!(waits.not_run.held, "{case}");
        // Three in a row, then one a pause, unless the log stops them before
        // the apply. Two of them ask at once, and one more consultation is
        // made on the schedule.
        assert!(
            (1..=13).contains(&scene.applies()),
            "{case}: {}",
            scene.applies()
        );
        assert!(
            scene.env.consults().len() <= 4,
            "{case}: {:?}",
            reasons(&scene)
        );
        assert!(scene.env.trials().is_empty(), "{case}");
        assert!(counted_failures(&scene).is_empty(), "{case}");
        assert_eq!(scene.lkg(&core).await, -5, "{case}");
        assert_eq!(scene.env.session().speed.reference, None, "{case}");
    }
}

#[tokio::test]
async fn a_crash_during_the_reference_is_none_of_a_retest_that_is_due() {
    let core = co(3);
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(core.as_str(), -5)]).await;
    save_waiting(&scene, &[(REAL_PPT, 900)], |s| {
        s.co_recheck = true;
        s.co_recheck_kept = vec![change(&core, -5)];
    })
    .await;
    scene.away();
    let scene = crash_during_the_reference(scene, "boot-1").await;
    fault_the_reference(&scene, Vec::new());
    // Nothing runs: what the crash alone left is seen.
    scene.back();
    let h = scene.spawn();
    wait_for(|| !counted_failures(&scene).is_empty()).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    let session = scene.env.session();
    assert_eq!(counted_failures(&scene), [TrialOutcome::Crashed]);
    assert!(session.co_recheck, "the re-test stays due");
    assert!(session.owed_step_backs.is_empty(), "{session:?}");
    assert_eq!(scene.env.trials(), []);
    assert_eq!(scene.lkg(&core).await, -5);
}

#[tokio::test]
async fn a_sleep_during_the_reference_costs_nothing_and_nobody_is_asked() {
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
    let (hwd, slept) = (scene.hwd.hwd.clone(), Arc::new(Mutex::new(0)));
    let nights = slept.clone();
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        let mut nights = nights.lock().unwrap();
        if run.load && at_factory(cpu) && *nights < 5 {
            *nights += 1;
            let _ = locked(&hwd).revert_to_lkg(aituner_schema::RevertReason::Sleep);
        }
        None
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(*slept.lock().unwrap(), 5);
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Passed]);
    assert!(counted_failures(&scene).is_empty());
    let told = reasons(&scene);
    let passed = [ConsultReason::TrialPassed];
    assert!(told.iter().all(|r| *r == passed), "{told:?}");
    assert_eq!(scene.env.session().limit_break_asks, 0);
}

#[tokio::test]
async fn a_daemon_that_takes_no_candidate_now_is_waited_for() {
    for error in [
        ApiError::Sleeping,
        ApiError::MonitorOnly,
        ApiError::GuardTripped,
    ] {
        let case = format!("{error:?}");
        let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
        scene.client.set_refusing("apply_candidate", error);
        scene.away();
        let h = scene.spawn();
        let began = h.clock.now_unix_ms();
        pass_time(&h, HOUR).await;
        let (tried, ended) = (scene.applies(), h.clock.now_unix_ms());
        // Between two tries it may be out of its slot for a moment.
        let session = scene.env.session();
        let waits = session.load_trial.or(session.trial).expect(&case);
        assert_eq!(waits.not_run.why, None, "{case}");
        assert_eq!((waits.interruptions, waits.broken_attempts), (0, 0));
        assert!(scene.env.consults().is_empty(), "{case}");
        assert!(counted_failures(&scene).is_empty(), "{case}");
        assert!(scene.env.trials().is_empty(), "{case}");
        // Never without the wait of ten seconds.
        let waits = usize::try_from((ended - began) / 10_000).unwrap();
        assert!((1..=waits + 1).contains(&tried), "{case}: {tried}");
        scene.client.set_refusing_none("apply_candidate");
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

#[tokio::test]
async fn an_error_logged_during_the_reference_is_not_the_kept_values() {
    // The brain vanished during it, and the log names a kept core.
    let core = co(3);
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(core.as_str(), -5)]).await;
    save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
    vanish_at(&scene, |ppt| ppt == FACTORY);
    scene.away();
    run_until_crash(scene.spawn()).await;
    log_mce_of_the_reference(&scene);
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(counted_failures(&scene), [TrialOutcome::Mce]);
    assert_eq!(scene.outcomes(&core, -5), []);
    assert_eq!(scene.lkg(&core).await, -5);
}

// What happens after the reference is off again.

/// The kept value of core 3 while the brain falls silent in the first run of
/// the reference, and what becomes of the reference then.
async fn silent_at_factory(core: &str) -> Scene {
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(core, -5)]).await;
    save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
    vanish_at(&scene, |ppt| ppt == FACTORY);
    scene.away();
    run_until_crash(scene.spawn()).await;
    scene
}

/// The daemon takes the reference back by itself.
async fn taken_back(scene: &Scene) {
    let reason = aituner_schema::RevertReason::HeartbeatLost;
    scene.hwd.hwd.lock().await.revert_to_lkg(reason).unwrap();
    scene.client.date_events().await;
}

/// A machine check of core 3 is logged now.
fn log_mce(scene: &Scene) {
    scene.bench.push_error(KernelError {
        at_unix_ms: scene.env.clock.now_unix_ms(),
        ..mce(Some(3))
    });
}

/// [`log_mce`] at a time at which the kernel would have found an error of what
/// was on before the reference.
fn log_mce_of_the_reference(scene: &Scene) {
    let minute = std::time::Duration::from_secs(60);
    scene.env.clock.advance(6 * minute);
    log_mce(scene);
}

fn hours_pass(scene: &Scene) {
    scene.env.clock.advance(3 * HOUR);
}

/// Runs with the user at the computer until the errors in the log were told.
async fn errors_taken_up(scene: &Scene) {
    scene.back();
    let h = scene.spawn();
    pass_time(&h, 8 * HOUR).await;
    h.close().await;
    assert_eq!(scene.env.session().speed.reference_run, None);
}

/// How often an error in the log was a reason to ask.
fn errors_told(scene: &Scene) -> usize {
    let told = reasons(scene);
    let error = [ConsultReason::ErrorEvent, ConsultReason::Monitoring];
    let is_error = |r: &&Vec<ConsultReason>| r.iter().any(|r| error.contains(r));
    told.iter().filter(is_error).count()
}

#[tokio::test]
async fn an_error_after_the_reference_was_off_is_the_kept_values() {
    let core = co(3);
    for during in [false, true] {
        let scene = silent_at_factory(&core).await;
        if during {
            log_mce_of_the_reference(&scene);
            scene.env.clock.advance(std::time::Duration::from_secs(60));
        }
        taken_back(&scene).await;
        assert_eq!(scene.hwd.cpu.value_of(&core), -5);
        hours_pass(&scene);
        log_mce(&scene);
        hours_pass(&scene);
        errors_taken_up(&scene).await;
        let at_factory = if during {
            vec![TrialOutcome::Mce]
        } else {
            Vec::new()
        };
        assert_eq!(counted_failures(&scene), at_factory, "{during}");
        assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce], "{during}");
        assert_eq!(scene.lkg(&core).await, -4, "{during}");
        let told = errors_told(&scene);
        assert!((1..=2).contains(&told), "{during}: {:?}", reasons(&scene));
    }
}

#[tokio::test]
async fn an_error_after_a_restart_of_the_daemon_is_the_kept_values() {
    let core = co(3);
    let mut scene = silent_at_factory(&core).await;
    scene.hwd.hwd.lock().await.shutdown();
    scene.client.date_events().await;
    scene.hwd = restart_real_hwd(scene.hwd, scene.env.dir.path(), RealHwdOptions::default()).await;
    scene.bench.set_cpu(scene.hwd.cpu.clone());
    hours_pass(&scene);
    log_mce(&scene);
    errors_taken_up(&scene).await;
    assert_eq!(counted_failures(&scene), []);
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce]);
    assert_eq!(scene.lkg(&core).await, -4);
}

/// Only the daemon is killed, and starts again in the same boot.
async fn daemon_killed(mut scene: Scene) -> Scene {
    let opts = RealHwdOptions::default();
    scene.hwd = restart_real_hwd(scene.hwd, scene.env.dir.path(), opts).await;
    scene.bench.set_cpu(scene.hwd.cpu.clone());
    scene.bench.set_boot("boot-0");
    scene.client.date_events().await;
    scene
}

#[tokio::test]
async fn a_daemon_killed_alone_during_the_reference_is_no_crash_of_the_computer() {
    let core = co(3);
    for (during, after) in [(false, false), (true, false), (false, true)] {
        let case = format!("error during it {during}, after it {after}");
        let mut scene = silent_at_factory(&core).await;
        // As often as limit trials would be stopped over crashes.
        for _ in 0..2 {
            scene = daemon_killed(scene).await;
            vanish_at(&scene, |ppt| ppt == FACTORY);
            scene.away();
            run_until_crash(scene.spawn()).await;
            assert_eq!(counted_failures(&scene), [], "{case}");
        }
        if during {
            log_mce_of_the_reference(&scene);
            scene.env.clock.advance(std::time::Duration::from_secs(60));
        }
        let scene = daemon_killed(scene).await;
        hours_pass(&scene);
        if after {
            log_mce(&scene);
            hours_pass(&scene);
        }
        errors_taken_up(&scene).await;
        let counted: &[TrialOutcome] = if during { &[TrialOutcome::Mce] } else { &[] };
        assert_eq!(counted_failures(&scene), counted, "{case}");
        let kept: &[TrialOutcome] = if after { &[TrialOutcome::Mce] } else { &[] };
        assert_eq!(scene.outcomes(&core, -5), kept, "{case}");
        assert_eq!(
            scene.lkg(&core).await,
            if after { -4 } else { -5 },
            "{case}"
        );
        let crash = [ConsultReason::Crash];
        assert!(!reasons(&scene).iter().any(|r| r == &crash), "{case}");
        assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
        // It was the third time: the user has to be seen to come back.
        scene.away();
        let h = scene.spawn();
        pass_time(&h, HOUR).await;
        scene.back();
        pass_time(&h, HOUR).await;
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

#[tokio::test]
async fn a_daemon_that_is_killed_in_each_reference_is_not_given_it_for_ever() {
    let mut scene = silent_at_factory(&co(3)).await;
    for kills in 1..=3 {
        scene = daemon_killed(scene).await;
        assert_eq!(scene.applies(), kills);
        if kills < 3 {
            vanish_at(&scene, |ppt| ppt == FACTORY);
            scene.away();
            run_until_crash(scene.spawn()).await;
        }
    }
    let h = scene.spawn();
    pass_time(&h, 12 * HOUR).await;
    // Like any attempt that could not be carried out: held until the user has
    // been back.
    assert_eq!(scene.applies(), 3);
    let waits = scene.waiting().unwrap();
    assert_eq!(waits.not_run.why, Some(NotRunReason::TakenBack));
    assert_eq!(counted_failures(&scene), []);
    scene.back();
    pass_time(&h, HOUR).await;
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

#[tokio::test]
async fn a_crash_during_the_reference_counts_where_the_boot_cannot_be_told() {
    let scene = silent_at_factory(&co(3)).await;
    let scene = daemon_killed(scene).await;
    scene.bench.forget_boot();
    errors_taken_up(&scene).await;
    assert_eq!(counted_failures(&scene), [TrialOutcome::Crashed]);
}

#[tokio::test]
async fn errors_before_and_during_the_reference_are_told_apart() {
    // Also where what is kept cannot be read at first.
    for lost in [false, true] {
        let (before, during) = (co(2), co(3));
        let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
        keep_real_step(&scene.hwd, &[(&before, -5), (&during, -5)]).await;
        save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
        vanish_at(&scene, |ppt| ppt == FACTORY);
        scene.away();
        run_until_crash(scene.spawn()).await;
        // Logged too late for the look before the apply.
        let mut session = scene.env.session();
        let applied_ms = session.speed.reference_run.as_ref().unwrap().applied_ms;
        session.last_check_ms = applied_ms - 10;
        scene.save(&session);
        scene.bench.push_error(KernelError {
            at_unix_ms: applied_ms - 1,
            ..mce(Some(2))
        });
        log_mce_of_the_reference(&scene);
        scene.env.clock.advance(std::time::Duration::from_secs(60));
        taken_back(&scene).await;
        if lost {
            scene.client.lose_next_reply("knobs");
        }
        errors_taken_up(&scene).await;
        assert_eq!(counted_failures(&scene), [TrialOutcome::Mce]);
        assert_eq!(scene.outcomes(&before, -5), [TrialOutcome::Mce]);
        assert_eq!(scene.lkg(&before).await, -4);
        assert_eq!(scene.outcomes(&during, -5), []);
        assert_eq!(scene.lkg(&during).await, -5);
    }
}

#[tokio::test]
async fn a_reference_kept_by_hand_is_over_and_a_changed_limit_like_any_other() {
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(REAL_PPT, 45)]).await;
    save_waiting(&scene, &[(REAL_PPT, 50)], |_| ()).await;
    vanish_at(&scene, |ppt| ppt == FACTORY);
    scene.away();
    run_until_crash(scene.spawn()).await;
    let now = std::time::Instant::now();
    scene.hwd.hwd.lock().await.promote_candidate(now).unwrap();
    scene.client.date_events().await;
    scene.client.inject_event(crate::limit_slot_ends::trip());
    hours_pass(&scene);
    log_mce(&scene);
    hours_pass(&scene);
    errors_taken_up(&scene).await;
    assert_eq!(counted_failures(&scene), []);
    assert_eq!(scene.lkg(REAL_PPT).await, FACTORY);
    assert!(scene.env.session().co_recheck);
}

/// The calls that a daemon out of reach does not answer.
const CALLS: [&str; 7] = [
    "status",
    "knobs",
    "events_since",
    "reserve_candidate",
    "apply_candidate",
    "revert",
    "set_goal",
];

#[tokio::test]
async fn an_error_while_the_reference_could_not_be_closed_is_the_kept_values() {
    // The daemon goes out of reach in the first run or with the apply, and
    // with it the user stops or does not.
    let core = co(3);
    for (at_apply, stop) in [(false, false), (false, true), (true, false)] {
        let case = format!("at the apply {at_apply}, stop {stop}");
        let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
        keep_real_step(&scene.hwd, &[(core.as_str(), -5)]).await;
        save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
        let gone = Arc::new(AtomicBool::new(false));
        let client = scene.client.clone();
        let (done, h) = (gone.clone(), scene.spawn());
        let commands = h.commands.clone();
        let vanish = move || {
            if !done.swap(true, Ordering::SeqCst) {
                CALLS.iter().for_each(|call| client.set_failing(call, true));
                if stop {
                    commands.try_send(Command::Stop).unwrap();
                }
            }
        };
        if at_apply {
            scene.client.on_call("apply_candidate", Box::new(vanish));
        } else {
            scene.bench.on_run(Box::new(move |_, run| {
                if run.load {
                    vanish();
                }
            }));
        }
        scene.away();
        wait_for(|| gone.load(Ordering::SeqCst)).await;
        pass_time(&h, HOUR).await;
        assert!(scene.env.session().speed.reference_run.is_some(), "{case}");
        let active = scene.hwd.hwd.lock().await.status().candidate_active;
        assert_eq!(active, !at_apply, "{case}");
        if active {
            taken_back(&scene).await;
        }
        pass_time(&h, HOUR).await;
        log_mce(&scene);
        scene.back();
        pass_time(&h, HOUR).await;
        let calls = CALLS.iter();
        calls.for_each(|call| scene.client.set_failing(call, false));
        if stop {
            h.send(Command::Start {
                goal: Goal::HighestPerformance,
                test_mode: TestMode::IdleOnly,
            })
            .await;
        }
        wait_for(|| !scene.outcomes(&core, -5).is_empty()).await;
        pass_time(&h, 8 * HOUR).await;
        // They hold a sender of the commands, which are to end.
        scene.bench.on_run(Box::new(|_, _| ()));
        scene.client.on_call("apply_candidate", Box::new(|| ()));
        h.close().await;
        assert_eq!(counted_failures(&scene), [], "{case}");
        assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce], "{case}");
        assert_eq!(scene.lkg(&core).await, -4, "{case}");
        assert_eq!(scene.env.session().speed.reference_run, None, "{case}");
    }
}

#[tokio::test]
async fn where_the_end_of_the_reference_cannot_be_told_the_kept_values_are_blamed_too() {
    type Hide = fn(&EventKind) -> bool;
    let reverted: Hide = |kind| matches!(kind, EventKind::CandidateReverted { .. });
    let core = co(3);
    // The event is lost, or its time cannot be right.
    for at in [None, Some(0), Some(u64::MAX)] {
        let scene = silent_at_factory(&core).await;
        taken_back(&scene).await;
        match at {
            None => scene.client.lose_events(reverted),
            Some(at) => scene.client.date_events_to(at, reverted).await,
        }
        hours_pass(&scene);
        log_mce(&scene);
        errors_taken_up(&scene).await;
        assert_eq!(counted_failures(&scene), [TrialOutcome::Mce], "{at:?}");
        assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce], "{at:?}");
        assert_eq!(scene.lkg(&core).await, -4, "{at:?}");
    }
}

#[tokio::test]
async fn errors_that_could_not_be_read_behind_the_reference_are_not_lost() {
    let core = co(3);
    let scene = silent_at_factory(&core).await;
    taken_back(&scene).await;
    hours_pass(&scene);
    log_mce(&scene);
    // The first look after the start fails.
    let failed = AtomicBool::new(false);
    scene
        .bench
        .on_log(Box::new(move |_| !failed.swap(true, Ordering::SeqCst)));
    errors_taken_up(&scene).await;
    assert_eq!(counted_failures(&scene), []);
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce]);
    assert_eq!(scene.lkg(&core).await, -4);
}

#[tokio::test]
async fn an_error_just_before_the_reference_is_the_kept_values() {
    let core = co(3);
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(core.as_str(), -5)]).await;
    save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
    // Logged between the last look at the log and the apply.
    let (bench, clock) = (scene.bench.clone(), scene.env.clock.clone());
    let once = AtomicBool::new(false);
    let log = Box::new(move || {
        if !once.swap(true, Ordering::SeqCst) {
            bench.push_error(KernelError {
                at_unix_ms: clock.now_unix_ms(),
                ..mce(Some(3))
            });
            clock.advance(std::time::Duration::from_millis(1));
        }
    });
    scene.client.on_call("reserve_candidate", log);
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(counted_failures(&scene), []);
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Mce]);
    assert_eq!(scene.lkg(&core).await, -4);
}

#[tokio::test]
async fn an_older_candidate_does_not_hide_the_crash_of_the_reference() {
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(REAL_PPT, 45)]).await;
    save_waiting(&scene, &[(REAL_PPT, 50)], |_| ()).await;
    // Logged between the last look at the events and the apply.
    let hwd = Mutex::new(Some(scene.hwd.hwd.clone()));
    let older = Box::new(move || {
        if let Some(hwd) = hwd.lock().unwrap().take() {
            let mut core = locked(&hwd);
            core.apply_candidate(&[change(REAL_PPT, 46)], std::time::Instant::now())
                .unwrap();
            core.revert_to_lkg(aituner_schema::RevertReason::Requested)
                .unwrap();
        }
    });
    scene.client.on_call("reserve_candidate", older);
    scene.away();
    let scene = crash_during_the_reference(scene, "boot-1").await;
    fault_the_reference(&scene, Vec::new());
    scene.back();
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(counted_failures(&scene), [TrialOutcome::Crashed]);
    assert_eq!(scene.env.trials(), []);
}

#[tokio::test]
async fn the_computer_may_sleep_while_the_reference_waits_for_the_daemon() {
    for test_now in [false, true] {
        let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], Vec::new()).await;
        scene
            .client
            .set_refusing("apply_candidate", ApiError::MonitorOnly);
        let refused = Arc::new(Mutex::new(Vec::new()));
        let (log, clock) = (refused.clone(), scene.env.clock.clone());
        let note = move || log.lock().unwrap().push(clock.now_unix_ms());
        scene.client.on_call("apply_candidate", Box::new(note));
        let released = Arc::new(Mutex::new(Vec::new()));
        let (log, clock) = (released.clone(), scene.env.clock.clone());
        let note = move || log.lock().unwrap().push(clock.now_unix_ms());
        scene.awake.on_release(Box::new(note));
        let h = scene.spawn();
        if test_now {
            wait_for(|| h.status.borrow().trial_waits).await;
            h.send(Command::TestNow).await;
        } else {
            scene.away();
        }
        wait_for(|| released.lock().unwrap().len() >= 2).await;
        h.close().await;
        let (refused, released) = (refused.lock().unwrap(), released.lock().unwrap());
        assert_eq!(refused[0], released[0], "test now {test_now}");
        assert_eq!(refused[1], released[1], "test now {test_now}");
    }
}

// Fans during the reference.

/// `kept` is kept and `values` wait on a computer with a fan curve point,
/// 150 from the factory.
async fn with_fan(kept: &[(&str, i32)], values: &[(&str, i32)]) -> Scene {
    let scene = Scene::with_fan(TestMode::IdleOnly, &[REAL_PPT, FAN], Vec::new()).await;
    for step in kept {
        keep_real_step(&scene.hwd, &[*step]).await;
    }
    save_waiting(&scene, values, |_| ()).await;
    scene.away();
    scene
}

/// The fan value at each run with a load, next to whether the CPU was at
/// factory. With `hot` a slow fan does not cool the CPU at factory values.
fn note_fan(scene: &Scene, hot: bool) -> Arc<Mutex<Vec<(bool, i32)>>> {
    let seen: Arc<Mutex<Vec<(bool, i32)>>> = Arc::default();
    let (log, hwd) = (seen.clone(), scene.hwd.hwd.clone());
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        if run.load {
            let mut core = locked(&hwd);
            let knobs = core.knobs();
            let fan = knobs.iter().find(|k| k.spec.id == id(FAN)).unwrap().current;
            log.lock().unwrap().push((at_factory(cpu), fan));
            if hot && at_factory(cpu) && fan < 150 {
                cpu.set_metric("cpu.temp_c", 99.0);
                core.tick(std::time::Instant::now());
                cpu.set_metric("cpu.temp_c", 55.0);
            }
        }
        None
    }));
    seen
}

#[tokio::test]
async fn a_slow_fan_is_at_factory_during_the_reference_and_a_fast_one_stays() {
    // 250 is further from factory than one change may slow a fan down.
    for (fan, measured_with) in [(100, 150), (150, 150), (200, 200), (250, 250)] {
        let scene = with_fan(&[(REAL_PPT, 65), (FAN, fan)], &[(REAL_PPT, 70)]).await;
        let seen = note_fan(&scene, true);
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 70)).await;
        h.close().await;
        let seen = seen.lock().unwrap().clone();
        let (reference, trial): (Vec<_>, Vec<_>) = seen.into_iter().partition(|(at, _)| *at);
        assert_eq!(reference, [(true, measured_with); 3], "{fan}");
        assert_eq!(trial, [(false, fan); 4], "{fan}");
        assert_eq!(scene.lkg(FAN).await, fan);
        assert_eq!(scene.outcomes(FAN, fan), [], "{fan}");
        assert_eq!(counted_failures(&scene), [], "{fan}");
        let reference = scene.env.session().speed.reference.unwrap();
        assert_eq!(reference.cooling, [(id(FAN), measured_with)].into());
        assert!(!reference.factory.contains_key(&id(FAN)));
    }
}

#[tokio::test]
async fn a_fan_value_that_failed_near_factory_does_not_keep_a_slow_fan_from_it() {
    let scene = with_fan(&[(FAN, 100)], &[(REAL_PPT, 900)]).await;
    let failed = TrialRecord {
        goal: Goal::HighestPerformance,
        knob: id(FAN),
        value: 145,
        outcome: TrialOutcome::Overheated,
        at_unix_ms: START_MS,
        measured: None,
        loads: None,
    };
    scene.env.store().record_trial(&failed).unwrap();
    let seen = note_fan(&scene, false);
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(seen.lock().unwrap()[..3], [(true, 150); 3]);
}

/// The computer crashes during the reference and the daemon starts again.
async fn crash_with_a_fan(mut scene: Scene) -> Scene {
    fault_the_reference(&scene, vec![RunFault::Crash]);
    let ended = run_until_crash(scene.spawn()).await;
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    let opts = RealHwdOptions {
        cooling: Some(crate::support::Cooling::default()),
        ..RealHwdOptions::default()
    };
    scene.hwd = restart_real_hwd(scene.hwd, scene.env.dir.path(), opts).await;
    scene
}

#[tokio::test]
async fn a_crash_during_the_reference_bars_no_fan_value() {
    for fan in [200, 100, 250] {
        let scene = with_fan(&[(FAN, fan)], &[(REAL_PPT, 900)]).await;
        let scene = crash_with_a_fan(scene).await;
        let mut core = scene.hwd.hwd.lock().await;
        // In steps the daemon allows, down to the slowest value.
        for value in [200, 150, 149, 100, 64] {
            let now = std::time::Instant::now();
            core.apply_candidate(&[change(FAN, value)], now).unwrap();
            core.promote_candidate(now).unwrap();
        }
    }
}

/// What the daemon does by itself after a failure at factory values, as the
/// model is told.
#[tokio::test]
async fn a_failure_at_factory_leaves_its_trace_in_the_daemon() {
    let scene = with_fan(&[(REAL_BOOST, 5000)], &[(REAL_PPT, 900)]).await;
    let scene = crash_with_a_fan(scene).await;
    let mut core = scene.hwd.hwd.lock().await;
    let now = std::time::Instant::now();
    core.apply_candidate(&[change(REAL_BOOST, REAL_BOOST_FACTORY)], now)
        .unwrap();
    core.promote_candidate(now).unwrap();
    let above = change(REAL_BOOST, REAL_BOOST_FACTORY + 25);
    let refused = format!("{:?}", core.apply_candidate(&[above], now));
    assert!(refused.contains("MarginTooSmall"), "{refused}");
    drop(core);

    // It overheats although the fan is at factory: a slow one goes for good.
    let scene = with_fan(&[(FAN, 100)], &[(REAL_PPT, 900)]).await;
    let (hwd, once) = (scene.hwd.hwd.clone(), AtomicBool::new(false));
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        if run.load && at_factory(cpu) && !once.swap(true, Ordering::SeqCst) {
            cpu.set_metric("cpu.temp_c", 99.0);
            locked(&hwd).tick(std::time::Instant::now());
            cpu.set_metric("cpu.temp_c", 55.0);
        }
        None
    }));
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(counted_failures(&scene), [TrialOutcome::Thermal]);
    assert_eq!(scene.outcomes(FAN, 100), [TrialOutcome::Overheated]);
    assert_eq!(scene.lkg(FAN).await, 150);
}

#[tokio::test]
async fn a_reference_holds_while_a_new_one_would_run_with_the_same_fans() {
    for (before, after, measured) in [
        (150, 150, 0),
        (200, 200, 0),
        // Both are put to factory for it.
        (150, 100, 0),
        (100, 120, 0),
        (200, 150, 3),
        (200, 210, 3),
        (150, 200, 3),
    ] {
        let case = format!("{before} -> {after}");
        let scene = with_fan(&[(FAN, before)], &[(REAL_PPT, 900)]).await;
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        let speed = scene.env.session().speed;
        assert!(speed.reference.is_some(), "{case}");
        if after != before {
            keep_real_step(&scene.hwd, &[(FAN, after)]).await;
        }
        save_waiting(&scene, &[(REAL_PPT, 880)], |s| s.speed = speed).await;
        let loads = note_loads(&scene);
        let h = scene.spawn();
        wait_for(|| scene.passed(REAL_PPT, 880)).await;
        h.close().await;
        assert_eq!(runs_at(&loads, FACTORY).len(), measured, "{case}");
    }
}

#[tokio::test]
async fn a_fan_the_daemon_does_not_put_to_factory_breaks_the_attempt_and_no_more() {
    let scene = with_fan(&[(FAN, 100)], &[(REAL_PPT, 900)]).await;
    let refusal = ApiError::KnobRejected {
        knob: id(FAN),
        rejection: Rejection::DeltaTooLarge { max: 40 },
    };
    scene.client.set_refusing("apply_candidate", refusal);
    let h = scene.spawn();
    pauses(&scene, &h).await;
    h.close().await;
    let waits = scene.waiting().unwrap();
    assert_eq!(waits.not_run.why, Some(NotRunReason::Refused));
    assert!(waits.not_run.held);
    // Three in a row, then one a pause.
    let tried = scene.applies();
    assert!((3..=13).contains(&tried), "{tried}");
    assert!(scene.env.consults().len() <= 4, "{:?}", reasons(&scene));
    assert_eq!(scene.lkg(FAN).await, 100);
    assert_eq!(scene.env.trials(), []);
    assert_eq!(counted_failures(&scene), []);
}

#[tokio::test]
async fn only_a_fan_faster_than_in_the_reference_explains_a_higher_speed() {
    use TrialOutcome::{Passed, Untested};
    // The fan kept, the one of the trial, and 150 from the factory.
    for (kept, tried, outcome) in [
        (150, Some(200), Passed),
        (200, Some(250), Passed),
        (100, Some(200), Passed),
        // As fast as in the reference, which a fast one stays on for.
        (200, None, Untested),
        (250, None, Untested),
        (100, Some(150), Untested),
        // Slower than in it.
        (100, None, Untested),
        (100, Some(140), Untested),
        (200, Some(150), Untested),
        (250, Some(200), Untested),
    ] {
        let case = format!("{kept}, {tried:?}");
        let mut values = vec![(REAL_PPT, 900)];
        values.extend(tried.map(|fan| (FAN, fan)));
        let scene = with_fan(&[(FAN, kept)], &values).await;
        show(&scene, 106.0, |ppt, _| ppt == 900);
        let trials = judged(&scene).await;
        assert_eq!(trials.len(), values.len(), "{case}: {trials:?}");
        let as_expected = trials.iter().all(|t| t.outcome == outcome);
        assert!(as_expected, "{case}: {trials:?}");
        if outcome == Passed {
            let ppt = trials.iter().find(|t| t.knob == id(REAL_PPT)).unwrap();
            assert_eq!(measured(ppt).slowdown_pct, -6, "{case}");
        }
    }
}

// The verdict.

/// `values` wait on a computer with `goal` that keeps `kept`, and may cost
/// `accepted` percent if the goal lets the model say so.
async fn accepting(
    goal: Goal,
    kept: &[(&str, i32)],
    values: &[(&str, i32)],
    accepted: u32,
) -> Scene {
    let env = RealEnv::new(EN, scripted(Vec::new()));
    let hwd = setup_real_hwd(env.dir.path(), goal).await;
    if !kept.is_empty() {
        keep_real_step(&hwd, kept).await;
    }
    let knobs: Vec<&str> = values.iter().map(|(knob, _)| *knob).collect();
    let scene = Scene::on(env, hwd, TestMode::IdleOnly, &knobs).await;
    save_waiting(&scene, values, |s| {
        s.goal = goal;
        s.plan.as_mut().unwrap().goal = goal;
        s.load_trial.as_mut().unwrap().max_slowdown_pct = Some(accepted);
    })
    .await;
    scene.away();
    scene
}

/// Runs until the waiting trial has an outcome and was told of.
async fn judged(scene: &Scene) -> Vec<TrialRecord> {
    let h = scene.spawn();
    wait_for(|| !scene.env.trials().is_empty()).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    scene.env.trials()
}

fn measured(record: &TrialRecord) -> &Measured {
    record.measured.as_ref().expect("a measurement")
}

const GOALS: [Goal; 3] = [
    Goal::CoolQuiet,
    Goal::CoolPerformance,
    Goal::HighestPerformance,
];

#[tokio::test]
async fn a_limit_that_costs_too_much_speed_is_taken_back_in_every_goal() {
    for goal in GOALS {
        let scene = accepting(goal, &[], &[(REAL_PPT, 65)], 20).await;
        let loads = note_loads(&scene);
        let tried = judged(&scene).await;
        assert_eq!(tried.len(), 1, "{goal:?}");
        assert_eq!(tried[0].outcome, TrialOutcome::TooSlow, "{goal:?}");
        let m = measured(&tried[0]);
        let accepted = if goal == Goal::CoolQuiet { 20 } else { 3 };
        assert_eq!((m.slowdown_pct, m.accepted_pct), (36, accepted), "{goal:?}");
        assert_eq!(scene.lkg(REAL_PPT).await, 1000, "{goal:?}");
        assert_eq!(scene.hwd.cpu.value_of(REAL_PPT), 1000, "{goal:?}");
        // Found before the patterns of the phase.
        assert_eq!(runs_at(&loads, 65), MEASURING, "{goal:?}");
        let said = reasons(&scene);
        assert_eq!(said[0], [ConsultReason::TrialTooSlow], "{goal:?}");
        let again = said.iter().skip(1).flatten();
        assert!(
            !again.into_iter().any(|r| *r == ConsultReason::TrialTooSlow),
            "{goal:?}: {said:?}"
        );
        assert_eq!(scene.waiting(), None, "{goal:?}");
        // A low speed is no failure of the computer.
        let session = scene.env.session();
        assert_eq!(session.limit_failures, 0);
        assert!(session.owed_step_backs.is_empty());
    }
}

#[tokio::test]
async fn the_accepted_loss_is_the_edge_and_only_cool_quiet_moves_it() {
    for (goal, accepted, outcome, used) in [
        (Goal::CoolQuiet, 20, TrialOutcome::TooSlow, 20),
        (Goal::CoolQuiet, 21, TrialOutcome::Passed, 21),
        (Goal::CoolPerformance, 21, TrialOutcome::TooSlow, 3),
        (Goal::HighestPerformance, 21, TrialOutcome::TooSlow, 3),
    ] {
        let case = format!("{goal:?} {accepted}");
        let scene = accepting(goal, &[], &[(REAL_PPT, 90)], accepted).await;
        let tried = judged(&scene).await;
        assert_eq!(tried.len(), 1, "{case}");
        assert_eq!(tried[0].outcome, outcome, "{case}");
        let m = measured(&tried[0]);
        assert_eq!((m.slowdown_pct, m.accepted_pct), (21, used), "{case}");
        let kept = if outcome == TrialOutcome::Passed {
            90
        } else {
            1000
        };
        assert_eq!(scene.lkg(REAL_PPT).await, kept, "{case}");
    }
}

#[tokio::test]
async fn a_model_that_names_no_loss_accepts_the_least() {
    let scene = accepting(Goal::CoolQuiet, &[], &[(REAL_PPT, 90)], 0).await;
    let mut session = scene.env.session();
    session.load_trial.as_mut().unwrap().max_slowdown_pct = None;
    scene.save(&session);
    let tried = judged(&scene).await;
    assert_eq!(tried[0].outcome, TrialOutcome::TooSlow);
    assert_eq!(measured(&tried[0]).accepted_pct, 3);
}

#[tokio::test]
async fn a_measurement_says_what_it_was_taken_under() {
    let core = co(3);
    let kept = [(REAL_TDC, 500), (core.as_str(), -5)];
    let tried = [(REAL_PPT, 90)];
    let scene = accepting(Goal::CoolQuiet, &kept, &tried, 30).await;
    // The counted run on all cores is what the two readings are of.
    scene.bench.on_window(Box::new(|cpu, window| {
        let hot = f64::from(cpu.value_of(REAL_PPT));
        window.metrics = [("cpu.package_w", hot - 0.4), ("cpu.temp_c", 71.6)]
            .map(|(metric, avg)| MetricSummary {
                metric: metric.parse().unwrap(),
                min: avg,
                avg,
                max: avg + 5.0,
                p95: avg,
            })
            .to_vec();
        if window.cpu.is_some() {
            window.metrics.clear();
        }
    }));
    let tried = judged(&scene).await;
    let m = measured(&tried[0]);
    assert_eq!(tried[0].outcome, TrialOutcome::Passed);
    let limits: Vec<(&str, i32)> = m.limits.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let mut expected = vec![
        (REAL_BOOST, REAL_BOOST_FACTORY),
        (REAL_PPT, 90),
        (REAL_TDC, 500),
        (REAL_EDC, 1000),
        (REAL_TEMP, 95),
    ];
    expected.sort_unstable();
    assert_eq!(limits, expected);
    assert_eq!(m.co.get(&id(&core)), Some(&-5));
    assert_eq!(m.co.len(), usize::from(REAL_CO_CORES));
    assert_eq!(m.factory.len(), m.limits.len() + m.co.len());
    assert_eq!(m.factory.get(&id(REAL_PPT)), Some(&1000));
    assert_eq!((m.package_w, m.max_temp_c), (Some(90), Some(77)));
}

#[tokio::test]
async fn the_slower_of_the_two_runs_decides() {
    for single in [true, false] {
        let scene = accepting(Goal::HighestPerformance, &[], &[(REAL_PPT, 900)], 0).await;
        scene.bench.on_window(Box::new(move |cpu, window| {
            let slow = cpu.value_of(REAL_PPT) == 900 && window.cpu.is_some() == single;
            window.iterations_per_s = if slow { 88.0 } else { 101.0 };
        }));
        let tried = judged(&scene).await;
        assert_eq!(tried[0].outcome, TrialOutcome::TooSlow, "{single}");
        assert_eq!(measured(&tried[0]).slowdown_pct, 13, "{single}");
    }
}

#[tokio::test]
async fn the_warm_up_is_not_counted() {
    for at in [FACTORY, 900] {
        let scene = accepting(Goal::HighestPerformance, &[], &[(REAL_PPT, 900)], 0).await;
        let warm = AtomicBool::new(false);
        scene.bench.on_window(Box::new(move |cpu, window| {
            let here = window.load && cpu.value_of(REAL_PPT) == at;
            if here && !warm.swap(true, Ordering::SeqCst) {
                window.iterations_per_s = 10.0;
            }
        }));
        let tried = judged(&scene).await;
        assert_eq!(tried[0].outcome, TrialOutcome::Passed, "{at}");
        assert_eq!(measured(&tried[0]).slowdown_pct, 3, "{at}");
    }
}

#[tokio::test]
async fn the_other_values_of_a_slow_trial_are_only_interrupted() {
    let core = co(0);
    let values = [(REAL_PPT, 65), (core.as_str(), -5)];
    let scene = accepting(Goal::CoolQuiet, &[], &values, 20).await;
    judged(&scene).await;
    assert_eq!(scene.outcomes(REAL_PPT, 65), [TrialOutcome::TooSlow]);
    assert_eq!(scene.outcomes(&core, -5), [TrialOutcome::Interrupted]);
    let trials = scene.env.trials();
    let other = trials.iter().find(|t| t.knob == id(&core)).unwrap();
    assert_eq!(other.measured, None);
    assert_eq!(scene.lkg(&core).await, 0);
}

#[tokio::test]
async fn a_limit_moved_toward_factory_is_measured_but_never_too_slow() {
    for (value, slowdown) in [(65, 36), (1000, 0)] {
        let scene = accepting(
            Goal::HighestPerformance,
            &[(REAL_PPT, 45)],
            &[(REAL_PPT, value)],
            0,
        )
        .await;
        let tried = judged(&scene).await;
        assert_eq!(tried[0].outcome, TrialOutcome::Passed, "{value}");
        assert_eq!(measured(&tried[0]).slowdown_pct, slowdown, "{value}");
        assert_eq!(scene.lkg(REAL_PPT).await, value);
    }
    // One limit away from it is enough to be judged.
    let kept = [(REAL_PPT, 45)];
    let values = [(REAL_PPT, 65), (REAL_TDC, 500)];
    let scene = accepting(Goal::HighestPerformance, &kept, &values, 0).await;
    let tried = judged(&scene).await;
    assert!(tried.iter().all(|t| t.outcome == TrialOutcome::TooSlow));
    assert_eq!(scene.lkg(REAL_PPT).await, 45);
}

#[tokio::test]
async fn an_undervolt_may_pay_for_a_lower_limit() {
    let core = co(0);
    let values = [(REAL_PPT, 90), (core.as_str(), -5)];
    let scene = accepting(Goal::HighestPerformance, &[], &values, 0).await;
    scene.bench.on_window(Box::new(|cpu, window| {
        if cpu.value_of("cpu.co.core0") < 0 {
            window.iterations_per_s += 25.0;
        }
    }));
    let tried = judged(&scene).await;
    // Faster than at factory, and the undervolt explains it.
    assert!(tried.iter().all(|t| t.outcome == TrialOutcome::Passed));
    let limit = tried.iter().find(|t| t.knob == id(REAL_PPT)).unwrap();
    assert_eq!(measured(limit).slowdown_pct, -4);
}

#[tokio::test]
async fn a_gain_on_one_core_does_not_hide_a_loss_on_all_of_them() {
    let core = co(0);
    let values = [(REAL_PPT, 65), (core.as_str(), -5)];
    let scene = accepting(Goal::CoolQuiet, &[], &values, 20).await;
    show(&scene, 110.0, |ppt, one| ppt == 65 && one);
    judged(&scene).await;
    assert_eq!(scene.outcomes(REAL_PPT, 65), [TrialOutcome::TooSlow]);
    assert_eq!(scene.lkg(REAL_PPT).await, 1000);
}

#[tokio::test]
async fn a_wrong_computation_in_a_measuring_run_condemns_the_values() {
    for run in 0..3 {
        let scene = accepting(Goal::CoolQuiet, &[], &[(REAL_PPT, 65)], 20).await;
        let made = Mutex::new(0);
        scene.bench.on_fault(Box::new(move |_, r, cpu| {
            if !r.load || cpu.value_of(REAL_PPT) != 65 {
                return None;
            }
            let mut made = made.lock().unwrap();
            *made += 1;
            (*made == run + 1).then(|| RunFault::Mismatch {
                count: 1,
                cpus: vec![0],
            })
        }));
        let tried = judged(&scene).await;
        assert_eq!(tried[0].outcome, TrialOutcome::ComputeMismatch, "{run}");
        assert_eq!(tried[0].measured, None, "{run}");
        assert_eq!(scene.lkg(REAL_PPT).await, 1000, "{run}");
    }
}

// Measurements that are no verdict.

/// Where `at` holds a load shows `speed` instead of what the rig makes of it.
fn show(scene: &Scene, speed: f64, at: impl Fn(i32, bool) -> bool + Send + 'static) {
    scene.bench.on_window(Box::new(move |cpu, window| {
        if window.load && at(cpu.value_of(REAL_PPT), window.cpu.is_some()) {
            window.iterations_per_s = speed;
        }
    }));
}

fn unmeasured(scene: &Scene) -> usize {
    let consults = scene.env.consults();
    let rejected = consults.iter().flat_map(|c| &c.rejections);
    rejected
        .filter(|r| {
            matches!(
                r,
                Rejected::Action {
                    reason: RejectReason::SpeedNotMeasured,
                    ..
                }
            )
        })
        .count()
}

#[tokio::test]
async fn a_measurement_that_cannot_be_right_is_no_verdict() {
    type At = fn(i32, bool) -> bool;
    let trial: At = |ppt, _| ppt == 900;
    let cases: [(&str, f64, At); 7] = [
        ("faster than factory", 103.1, trial),
        ("one core faster", 103.1, |ppt, one| ppt == 900 && one),
        ("nothing done", 0.0, trial),
        ("one core did nothing", 0.0, |ppt, one| ppt == 900 && one),
        ("no number", f64::NAN, trial),
        ("no end", f64::INFINITY, trial),
        ("no reference", 0.0, |ppt, _| ppt == FACTORY),
    ];
    for (case, speed, at) in cases {
        let scene = accepting(Goal::HighestPerformance, &[], &[(REAL_PPT, 900)], 0).await;
        show(&scene, speed, at);
        let loads = note_loads(&scene);
        let h = scene.spawn();
        wait_for(|| !scene.env.trials().is_empty()).await;
        wait_for(|| unmeasured(&scene) >= 1).await;
        let told = h.status.borrow().limit_trial_wait.clone();
        pass_time(&h, HOUR).await;
        h.close().await;
        let tried = scene.env.trials();
        assert_eq!(tried.len(), 1, "{case}");
        assert_eq!(tried[0].outcome, TrialOutcome::Untested, "{case}");
        assert_eq!(tried[0].measured, None, "{case}");
        // Three measurements, each against a reference of its own.
        assert_eq!(runs_at(&loads, FACTORY).len(), 9, "{case}");
        assert_eq!(scene.lkg(REAL_PPT).await, 1000, "{case}");
        assert_eq!(scene.waiting(), None, "{case}");
        assert_eq!(unmeasured(&scene), 1, "{case}");
        let told = told.unwrap_or_default();
        assert!(told.contains("could not be measured"), "{case}: {told}");
        assert!(told.contains("was not kept"), "{case}: {told}");
        assert!(!scene.env.session().limit_trials_stopped, "{case}");
        assert!(!scene.hwd.hwd.lock().await.status().candidate_active);
    }
}

#[tokio::test]
async fn values_that_were_never_on_are_not_said_to_be_taken_back() {
    use aituner_ai::Lang;
    for (lang, says, not) in [
        (Lang::En, "was not kept", "taken back"),
        (Lang::Tr, "kalıcı yapılmadı", "geri alındı"),
    ] {
        let env = RealEnv::new(lang, scripted(Vec::new()));
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        let scene = Scene::on(env, hwd, TestMode::IdleOnly, &[REAL_PPT]).await;
        save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
        show(&scene, 0.0, |ppt, _| ppt == FACTORY);
        let loads = note_loads(&scene);
        scene.away();
        let h = scene.spawn();
        wait_for(|| h.status.borrow().limit_trial_wait.is_some() && !scene.env.trials().is_empty())
            .await;
        let told = h.status.borrow().limit_trial_wait.clone().unwrap();
        h.close().await;
        assert_eq!(runs_at(&loads, 900), []);
        assert!(told.contains(says) && !told.contains(not), "{told}");
    }
}

#[tokio::test]
async fn a_speed_within_the_allowance_above_factory_is_a_verdict() {
    let scene = accepting(Goal::HighestPerformance, &[], &[(REAL_PPT, 900)], 0).await;
    show(&scene, 103.0, |ppt, _| ppt == 900);
    let tried = judged(&scene).await;
    assert_eq!(tried[0].outcome, TrialOutcome::Passed);
    assert_eq!(measured(&tried[0]).slowdown_pct, -3);
}

#[tokio::test]
async fn a_kept_undervolt_or_boost_explains_a_higher_speed() {
    let core = co(3);
    for (kept, value) in [(core.as_str(), -5), (REAL_BOOST, REAL_BOOST_FACTORY + 25)] {
        let scene = accepting(
            Goal::HighestPerformance,
            &[(kept, value)],
            &[(REAL_PPT, 900)],
            0,
        )
        .await;
        show(&scene, 110.0, |ppt, _| ppt == 900);
        let tried = judged(&scene).await;
        assert_eq!(tried[0].outcome, TrialOutcome::Passed, "{kept}");
        assert_eq!(measured(&tried[0]).slowdown_pct, -10, "{kept}");
    }
}

#[tokio::test]
async fn a_measurement_that_comes_right_ends_the_row() {
    let scene = accepting(Goal::HighestPerformance, &[], &[(REAL_PPT, 900)], 0).await;
    let made = Mutex::new(0);
    // Two attempts of three runs show nothing.
    scene.bench.on_window(Box::new(move |cpu, window| {
        if window.load && cpu.value_of(REAL_PPT) == 900 {
            let mut made = made.lock().unwrap();
            *made += 1;
            if *made <= 6 {
                window.iterations_per_s = 0.0;
            }
        }
    }));
    let tried = judged(&scene).await;
    assert_eq!(tried[0].outcome, TrialOutcome::Passed);
    assert_eq!(scene.env.session().speed.unclear, 0);
}

#[tokio::test]
async fn test_now_tries_an_unclear_measurement_again_by_itself() {
    let scene = accepting(Goal::HighestPerformance, &[], &[(REAL_PPT, 900)], 0).await;
    scene.back();
    show(&scene, 0.0, |ppt, _| ppt == 900);
    let h = scene.spawn();
    wait_for(|| h.status.borrow().trial_waits).await;
    h.send(Command::TestNow).await;
    wait_for(|| !scene.env.trials().is_empty()).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Untested]);
    assert_eq!(scene.applies(), 6);
}

#[tokio::test]
async fn a_second_trial_that_cannot_be_measured_stops_limit_trials() {
    for (lang, says) in [
        (aituner_ai::Lang::En, "speed could not be measured"),
        (aituner_ai::Lang::Tr, "hız ölçülemedi"),
    ] {
        let env = RealEnv::new(lang, scripted(vec![propose(&[(REAL_PPT, 880)])]));
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        let scene = Scene::on(env, hwd, TestMode::IdleOnly, &[REAL_PPT]).await;
        save_waiting(&scene, &[(REAL_PPT, 900)], |_| ()).await;
        show(&scene, 0.0, |ppt, _| ppt < FACTORY);
        scene.away();
        let h = scene.spawn();
        wait_for(|| h.status.borrow().limit_trials_stopped).await;
        let applied = scene.applies();
        pass_time(&h, 8 * HOUR).await;
        let status = h.status.borrow().clone();
        let text = status.last_explain.unwrap();
        assert!(text.contains(says), "{text}");
        for value in [900, 880] {
            assert_eq!(scene.outcomes(REAL_PPT, value), [TrialOutcome::Untested]);
        }
        // Three measurements for each of the two, and nothing after them.
        assert_eq!(applied, 12);
        assert_eq!(scene.applies(), applied);
        assert_eq!(unmeasured(&scene), 2);
        h.send(Command::Start {
            goal: Goal::HighestPerformance,
            test_mode: TestMode::IdleOnly,
        })
        .await;
        wait_for(|| !h.status.borrow().limit_trials_stopped).await;
        h.close().await;
        let speed = scene.env.session().speed;
        assert_eq!((speed.unmeasured_trials, speed.stop), (0, None));
    }
}

// What the model and the user are told.

#[tokio::test]
async fn that_a_trial_could_not_be_run_is_not_told_once_its_values_are_on() {
    let scene = accepting(Goal::HighestPerformance, &[], &[(REAL_PPT, 900)], 0).await;
    let mut session = scene.env.session();
    session.speed.reference = Some(crate::support::known_reference());
    session.load_trial.as_mut().unwrap().not_run.why = Some(NotRunReason::LoadFailed);
    scene.save(&session);
    vanish_at(&scene, |ppt| ppt == 900);
    run_until_crash(scene.spawn()).await;
    // As a restart during the run finds it.
    let left = scene.env.session().trial.unwrap();
    assert_eq!(left.not_run.why, None);
    assert!(!left.not_run.held);
    scene.back();
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    let note = h.status.borrow().limit_trial_wait.clone();
    h.close().await;
    assert_eq!(scene.waiting().unwrap().not_run.why, None);
    let note = note.unwrap_or_default();
    assert!(!note.contains("could not be run"), "{note}");
}

#[tokio::test]
async fn the_model_is_told_what_a_limit_cost_only_under_the_present_factory_values() {
    let scene = accepting(Goal::CoolQuiet, &[], &[(REAL_PPT, 65)], 20).await;
    // A verdict from before the limits of the computer were set anew.
    let ppt = id(REAL_PPT);
    let old = TrialRecord {
        goal: Goal::CoolQuiet,
        knob: ppt.clone(),
        value: 60,
        outcome: TrialOutcome::TooSlow,
        at_unix_ms: 1,
        measured: Some(Measured {
            slowdown_pct: 40,
            accepted_pct: 20,
            limits: [(ppt.clone(), 60)].into(),
            co: Default::default(),
            factory: [(ppt, 142)].into(),
            package_w: None,
            max_temp_c: None,
        }),
        loads: None,
    };
    scene.env.store().record_trial(&old).unwrap();
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    h.close().await;
    let told = &scene.env.consults()[0].history;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (told[0].value, told[0].outcome),
        (65, TrialOutcome::TooSlow)
    );
    let cost = measured(&told[0]);
    assert_eq!((cost.slowdown_pct, cost.accepted_pct), (36, 20));
    // Only what was off factory, and not the factory values once more.
    assert_eq!(cost.limits, [(id(REAL_PPT), 65)].into());
    assert!(cost.co.is_empty() && cost.factory.is_empty());
}

#[tokio::test]
async fn a_new_limit_trial_starts_a_new_row_of_measurements() {
    // The first attempt at 900 shows nothing; then the model asks for 880.
    let answers = vec![propose(&[(REAL_PPT, 880)])];
    let scene = waiting(TestMode::IdleOnly, &[(REAL_PPT, 900)], answers).await;
    let mut session = scene.env.session();
    session.speed.unclear = 2;
    session.pending_reasons = vec![ConsultReason::ErrorEvent];
    scene.save(&session);
    let made = Mutex::new(0);
    scene.bench.on_window(Box::new(move |cpu, window| {
        if window.load && cpu.value_of(REAL_PPT) == 880 {
            let mut made = made.lock().unwrap();
            *made += 1;
            if *made <= 3 {
                window.iterations_per_s = 0.0;
            }
        }
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| !scene.outcomes(REAL_PPT, 880).is_empty()).await;
    h.close().await;
    assert_eq!(scene.outcomes(REAL_PPT, 880), [TrialOutcome::Passed]);
}
