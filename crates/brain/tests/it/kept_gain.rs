//! What the kept curve-optimizer values gain: measured once by the program,
//! at factory and at the kept values, when nothing else is to be done.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{
    ConsultReason, Difference, KeptGain, Lang, LoadGain, MetricSummary, NoDifference, TrialOutcome,
};
use aituner_brain::{BenchRun, Clock, Command, ExecOutcome, GainState, Interrupt, Session};
use aituner_schema::{
    EventKind, GainMeasurement, GainStage, Goal, KnobChange, PatternKind, RevertReason, Stage,
    TestMode,
};
use aituner_stress::WORKLOAD_VERSION;

use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::monitor::mce_at;
use crate::recheck::BrokenAwake;
use crate::speed::locked;
use crate::support::{
    ExecHarness, FAN, REAL_BOOST, REAL_PPT, RealCpuHandle, RealHwdOptions, RunFault,
    restart_real_hwd,
};
use crate::waits::SilentAwake;

const DAY: Duration = Duration::from_secs(24 * 3600);
const ALL: PatternKind = PatternKind::CpuAllCoreHeavy;
const LIGHT: PatternKind = PatternKind::CpuSingleCoreLight;

/// Speed, package power and highest temperature of a run.
type Shown = (f64, f64, f64);

/// What the computer shows on all cores and on one, at factory and as kept.
#[derive(Clone, Copy)]
struct Computer {
    factory: [Shown; 2],
    kept: [Shown; 2],
}

const BETTER: Computer = Computer {
    factory: [(1000.0, 150.0, 84.0), (100.0, 40.0, 60.0)],
    kept: [(1034.0, 141.0, 79.0), (101.9, 38.9, 58.1)],
};

fn metric(name: &str, avg: f64, max: f64) -> MetricSummary {
    MetricSummary {
        metric: name.parse().unwrap(),
        min: 0.0,
        avg,
        max,
        p95: avg,
    }
}

fn show(scene: &Scene, computer: Computer) {
    scene.bench.on_window(Box::new(move |cpu, window| {
        let of = match cpu.value_of(&co(1)) {
            0 => computer.factory,
            _ => computer.kept,
        };
        let (speed, watts, temp) = of[usize::from(window.pattern != ALL)];
        window.iterations_per_s = speed;
        window.metrics = vec![
            metric("cpu.package_w", watts, watts + 20.0),
            metric("cpu.temp_c", temp - 7.0, temp),
        ];
    }));
}

/// `runs` without those that measure the gain, for a scene that is about
/// something else and goes on until nothing is left to do.
pub(crate) fn without_gain(runs: &[BenchRun]) -> Vec<BenchRun> {
    let others = runs.iter().filter(|r| r.phase_id != "co_gain");
    others.cloned().collect()
}

/// The value of core 1, that of the power limit and the run, of every load.
type Loads = Arc<Mutex<Vec<(i32, i32, BenchRun)>>>;

fn note_loads(scene: &Scene) -> Loads {
    let loads = Loads::default();
    let (seen, cpu) = (loads.clone(), scene.hwd.cpu.clone());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load {
            let at = (cpu.value_of(&co(1)), cpu.value_of(REAL_PPT));
            seen.lock().unwrap().push((at.0, at.1, run.clone()));
        }
    }));
    loads
}

/// Cores 1 and 2 are kept at -5 and every phase is done. The user is away.
async fn done_with(lang: Lang, edit: impl FnOnce(&mut Session)) -> Scene {
    let env = RealEnv::new(lang, scripted(Vec::new()));
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let (one, two) = (co(1), co(2));
    keep_real_step(&hwd, &[(REAL_PPT, 900), (&one, -5), (&two, -5)]).await;
    let scene = Scene::on(env, hwd, TestMode::IdleOnly, &[&one, &two]).await;
    monitoring(&scene, edit).await;
    show(&scene, BETTER);
    scene.away();
    scene
}

async fn monitoring(scene: &Scene, edit: impl FnOnce(&mut Session)) {
    let (one, two) = (co(1), co(2));
    let mut session = scene.session(&[&one, &two], ALL_CORE).await;
    session.phase_index = 1;
    edit(&mut session);
    scene.save(&session);
}

async fn done() -> Scene {
    done_with(EN, |_| ()).await
}

fn gain(scene: &Scene) -> GainState {
    scene.env.session().gain
}

fn co_on(scene: &Scene) -> [i32; 2] {
    [1, 2].map(|n| scene.hwd.cpu.value_of(&co(n)))
}

/// The runs of `loads`: the value of core 1, the load and its CPU.
fn shape(loads: &Loads) -> Vec<(i32, PatternKind, Option<u32>)> {
    let loads = loads.lock().unwrap();
    loads
        .iter()
        .map(|(at, _, r)| (*at, r.kind, r.cpu))
        .collect()
}

/// A warm-up, all cores and one core at factory, and the same as kept.
fn whole() -> Vec<(i32, PatternKind, Option<u32>)> {
    let half = |at| [(at, ALL, None), (at, ALL, None), (at, LIGHT, Some(1))];
    [half(0), half(-5)].concat()
}

/// Faults the loads that run while core 1 has the value `at`.
fn fault_at(scene: &Scene, at: i32, fault: RunFault, times: usize) {
    let mut left = times;
    scene
        .bench
        .on_fault(Box::new(move |_, run, cpu: &RealCpuHandle| {
            let its = run.load && cpu.value_of(&co(1)) == at && left > 0;
            left -= usize::from(its);
            its.then(|| fault.clone())
        }));
}

#[tokio::test]
async fn the_gain_is_measured_once_at_factory_and_at_the_kept_values() {
    for (lang, text) in [
        (
            Lang::En,
            "What the kept Curve Optimizer values change, as the program measured it with the \
             same loads at factory and at the kept values. \
             Heavy load on all cores: speed 3.4 percent higher, average package power 150 W at \
             factory and 141 W now, highest temperature 84 °C at factory and 79 °C now. \
             Light load on core 1: no measurable difference in speed, no measurable difference \
             in package power, no measurable difference in temperature.",
        ),
        (
            Lang::Tr,
            "Korunan Curve Optimizer değerlerinin değiştirdiği, programın aynı yükleri fabrika \
             değerlerinde ve korunan değerlerde çalıştırarak ölçtüğü hâliyle. \
             Bütün çekirdeklerde ağır yük: hız yüzde 3,4 arttı, ortalama işlemci gücü fabrikada \
             150 W, şimdi 141 W, en yüksek sıcaklık fabrikada 84 °C, şimdi 79 °C. \
             Çekirdek 1 üzerinde hafif yük: hızda ölçülebilir fark yok, işlemci gücünde \
             ölçülebilir fark yok, sıcaklıkta ölçülebilir fark yok.",
        ),
    ] {
        let scene = done_with(lang, |_| ()).await;
        let loads = note_loads(&scene);
        let h = scene.spawn();
        wait_for(|| h.status.borrow().kept_gain.is_some()).await;
        assert_eq!(h.status.borrow().kept_gain.as_deref(), Some(text));
        assert_eq!(shape(&loads), whole());
        assert_eq!(scene.lkg(&co(1)).await, -5);
        assert_eq!(co_on(&scene), [-5, -5]);
        // Nothing changes: it is not made again, also not after a restart.
        pass_time(&h, 3 * DAY).await;
        h.close().await;
        let h = scene.spawn();
        assert_eq!(h.status.borrow().kept_gain.as_deref(), Some(text));
        pass_time(&h, 3 * DAY).await;
        h.close().await;
        let made = loads.lock().unwrap().clone();
        assert_eq!(made.len(), 6);
        // One recipe: the lengths are equal, and only the core values differ.
        assert!(made.iter().all(|(_, ppt, _)| *ppt == 900));
        assert!(made.iter().all(|(.., r)| r.duration == made[0].2.duration));
        // It is no trial, and nobody is asked over it.
        assert_eq!(scene.env.trials(), []);
        assert!(scene.env.consults().is_empty());
        assert_eq!(scene.client.count("promote"), 0);
        assert_eq!(scene.env.session().speed.reference_run, None);
    }
}

#[tokio::test]
async fn it_is_measured_again_when_a_kept_value_or_a_limit_changed_and_only_then() {
    let scene = done().await;
    let loads = note_loads(&scene);
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    for (knob, value) in [(co(2), -10), (REAL_PPT.to_owned(), 850)] {
        loads.lock().unwrap().clear();
        scene.back();
        keep_real_step(&scene.hwd, &[(&knob, value)]).await;
        let h = scene.spawn();
        // What was measured is of the values before.
        wait_for(|| h.status.borrow().kept_gain.is_none() && gain(&scene).result.is_none()).await;
        scene.away();
        wait_for(|| gain(&scene).result.is_some()).await;
        pass_time(&h, DAY).await;
        h.close().await;
        let made = shape(&loads);
        let measured = made.iter().filter(|(at, ..)| *at == 0).count();
        assert_eq!(measured, 3, "{knob}: {made:?}");
        assert_eq!(gain(&scene).of[&id(&knob)], value);
    }
}

/// The two halves are compared with each other, but what is shown is what the
/// loads of an earlier version found.
#[tokio::test]
async fn it_is_measured_again_once_the_loads_are_others() {
    let scene = done().await;
    let loads = note_loads(&scene);
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    for (version, measured) in [(1, 3), (WORKLOAD_VERSION, 0)] {
        loads.lock().unwrap().clear();
        let mut session = scene.env.session();
        session.workload_version = version;
        scene.save(&session);
        let h = scene.spawn();
        wait_for(|| gain(&scene).result.is_some()).await;
        pass_time(&h, DAY).await;
        h.close().await;
        let made = shape(&loads);
        let at_factory = made.iter().filter(|(at, ..)| *at == 0).count();
        assert_eq!(at_factory, measured, "{version}: {made:?}");
    }
}

#[tokio::test]
async fn small_and_missing_figures_are_no_gain() {
    let same = Computer {
        factory: [(1000.0, 150.0, 84.0), (100.0, 40.0, 60.0)],
        kept: [(1019.9, 145.6, 82.1), (98.1, 41.1, 61.9)],
    };
    let below = Difference::Not(NoDifference::BelowMeasurable);
    let nothing = LoadGain {
        speed_pct: below,
        package_w: below,
        max_temp_c: below,
    };
    let scene = done_with(EN, |s| s.next_consult_minutes = Some(600)).await;
    show(&scene, same);
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    h.close().await;
    let expected = KeptGain {
        all_core: nothing,
        single_core: nothing,
        core: 1,
    };
    assert_eq!(scene.env.consults()[0].kept_gain, Some(expected));

    let scene = done_with(EN, |s| s.next_consult_minutes = Some(600)).await;
    scene.bench.on_window(Box::new(|cpu, window| {
        window.metrics.clear();
        window.iterations_per_s = match cpu.value_of(&co(1)) {
            0 => 100.0,
            _ => 98.0,
        };
    }));
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    let text = h.status.borrow().kept_gain.clone().unwrap();
    h.close().await;
    let told = scene.env.consults()[0].kept_gain.clone().unwrap();
    let missing = Difference::Not(NoDifference::NotMeasured);
    assert_eq!(told.all_core.speed_pct, Difference::Of(-2.0));
    assert_eq!(told.all_core.package_w, missing);
    assert_eq!(told.all_core.max_temp_c, missing);
    assert!(text.contains("speed 2.0 percent lower"), "{text}");
    assert!(text.contains("package power not measured"), "{text}");
}

/// Two figures that count as different do not read alike.
#[tokio::test]
async fn figures_that_differ_are_not_shown_as_the_same_number() {
    for (lang, watts, words) in [
        (Lang::En, (20.4, 19.6), "20.4 W at factory and 19.6 W now"),
        (Lang::En, (2.04, 1.96), "2.04 W at factory and 1.96 W now"),
        (Lang::En, (40.0, 36.0), "40 W at factory and 36 W now"),
        (Lang::Tr, (20.4, 19.6), "fabrikada 20,4 W, şimdi 19,6 W"),
    ] {
        let scene = done_with(lang, |_| ()).await;
        let mut computer = BETTER;
        computer.factory[1].1 = watts.0;
        computer.kept[1].1 = watts.1;
        show(&scene, computer);
        let h = scene.spawn();
        wait_for(|| h.status.borrow().kept_gain.is_some()).await;
        let text = h.status.borrow().kept_gain.clone().unwrap();
        h.close().await;
        assert!(text.contains(words), "{text}");
    }
}

#[tokio::test]
async fn the_model_is_told_with_the_next_question_and_none_is_asked_for_it() {
    let scene = done_with(EN, |s| s.next_consult_minutes = Some(600)).await;
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    assert!(scene.env.consults().is_empty());
    wait_for(|| !scene.env.consults().is_empty()).await;
    h.close().await;
    let consult = &scene.env.consults()[0];
    assert_eq!(consult.reasons, [ConsultReason::Scheduled]);
    let told = consult.kept_gain.clone().unwrap();
    assert_eq!(told.all_core.speed_pct, Difference::Of(3.4));
    assert_eq!(told.all_core.package_w, Difference::Of(-9.0));
    assert_eq!(told.all_core.max_temp_c, Difference::Of(-5.0));
    // The runs are none of a trial or of a re-test.
    assert!(consult.windows.is_empty());
    assert!(consult.events.is_empty(), "{:?}", consult.events);
}

// It gives way to everything else.

#[tokio::test]
async fn nothing_is_measured_with_the_user_there_or_nothing_kept() {
    let scene = done().await;
    scene.back();
    let loads = note_loads(&scene);
    let h = scene.spawn();
    pass_time(&h, DAY).await;
    h.close().await;
    assert!(shape(&loads).is_empty());

    let scene = Scene::new(TestMode::IdleOnly, &[&co(1), &co(2)], Vec::new()).await;
    monitoring(&scene, |_| ()).await;
    scene.away();
    let loads = note_loads(&scene);
    let h = scene.spawn();
    pass_time(&h, DAY).await;
    assert_eq!(h.status.borrow().kept_gain, None);
    h.close().await;
    assert!(shape(&loads).is_empty());
}

#[tokio::test]
async fn a_due_question_a_retest_and_an_open_phase_go_first() {
    // The question comes at its time, and the measurement does not reach it.
    let scene = done_with(EN, |s| s.next_consult_minutes = Some(5)).await;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (log, clock) = (asked.clone(), scene.env.clock.clone());
    let consults = scene.env.consults.clone();
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load {
            let made = consults.lock().unwrap().len();
            log.lock().unwrap().push((made, clock.now_unix_ms()));
        }
    }));
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    assert!(asked.lock().unwrap().iter().all(|(made, _)| *made >= 1));

    // The kept values are tested again before.
    let scene = done_with(EN, |s| s.co_recheck = true).await;
    let loads = note_loads(&scene);
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    let retest = [(-5, LIGHT, Some(1)), (-5, LIGHT, Some(2)), (-5, ALL, None)];
    assert_eq!(shape(&loads), [&retest[..], &whole()[..]].concat());

    // So does a limit trial that waited for the user to be away.
    let scene = Scene::new(TestMode::IdleOnly, &[REAL_PPT], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(&co(1), -5), (&co(2), -5)]).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.phase_index = 1;
    session.load_trial = Some(waiting_ppt_trial());
    scene.save(&session);
    scene.away();
    let loads = note_loads(&scene);
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    assert!(scene.passed(REAL_PPT, 900));
    let made = loads.lock().unwrap().clone();
    let first = made.iter().position(|(.., r)| r.phase_id == "co_gain");
    assert_eq!(first, Some(made.len() - 6));

    // Not while a phase is open.
    let scene = done_with(EN, |s| {
        s.phase_index = 0;
        s.next_consult_minutes = Some(1000);
    })
    .await;
    let loads = note_loads(&scene);
    let h = scene.spawn();
    pass_time(&h, 10 * HOUR).await;
    h.close().await;
    assert!(shape(&loads).is_empty());
}

// It is cut, or fails.

#[tokio::test]
async fn a_return_of_the_user_has_the_whole_pair_made_again_later() {
    for cut_in in 0..6 {
        let scene = done().await;
        let loads = note_loads(&scene);
        let run = scene.bench.runs().len() + cut_in;
        scene
            .bench
            .fault_at(run, RunFault::Cut(Interrupt::UserReturned));
        let h = scene.spawn();
        wait_for(|| gain(&scene).cuts == 1).await;
        assert_eq!(co_on(&scene), [-5, -5], "{cut_in}");
        wait_for(|| gain(&scene).result.is_some()).await;
        h.close().await;
        let made = shape(&loads);
        assert_eq!(made.len(), cut_in + 1 + 6, "{cut_in}: {made:?}");
        assert_eq!(made[cut_in + 1..], whole(), "{cut_in}");
        assert_eq!(gain(&scene).tries, 0, "{cut_in}");
        assert!(scene.env.consults().is_empty(), "{cut_in}");
        assert_eq!(scene.env.trials(), [], "{cut_in}");
    }
}

/// A user whose pauses are all too short is loaded less and less often.
#[tokio::test]
async fn cuts_make_it_rarer() {
    let scene = done().await;
    fault_at(
        &scene,
        0,
        RunFault::Cut(Interrupt::UserReturned),
        usize::MAX,
    );
    let loads = note_loads(&scene);
    let h = scene.spawn();
    pass_time(&h, 4 * DAY).await;
    h.close().await;
    let made = shape(&loads).len();
    assert!((5..=10).contains(&made), "{made}");
    assert_eq!(gain(&scene).result, None);
    assert!(scene.env.consults().is_empty());
}

#[tokio::test]
async fn a_measurement_that_keeps_failing_is_given_up_and_nobody_is_asked() {
    for at in [0, -5] {
        let scene = done().await;
        fault_at(&scene, at, RunFault::Error("no bench".into()), usize::MAX);
        let loads = note_loads(&scene);
        let h = scene.spawn();
        pass_time(&h, 5 * DAY).await;
        let text = h.status.borrow().kept_gain.clone().unwrap();
        h.close().await;
        assert!(text.contains("could not be measured"), "{text}");
        assert_eq!(gain(&scene).tries, 3, "{at}");
        let failed = shape(&loads).iter().filter(|(on, ..)| *on == at).count();
        assert_eq!(failed, 3, "{at}");
        assert!(scene.env.consults().is_empty(), "{at}");
        assert_eq!(scene.env.trials(), [], "{at}");
        assert_eq!(co_on(&scene), [-5, -5], "{at}");
        let session = scene.env.session();
        assert!(!session.limit_trials_stopped && session.pending_reasons.is_empty());
    }
}

/// The program ends in the load each time, as one that is killed: what was
/// stored before the run counts.
#[tokio::test]
async fn a_program_that_ends_in_it_does_not_begin_it_for_ever() {
    for at in [0, -5] {
        let scene = done().await;
        let loads = note_loads(&scene);
        for n in 1..=5 {
            // Nothing is written after a crash, which ends the program here.
            fault_at(&scene, at, RunFault::Crash, 1);
            let h = scene.spawn();
            if n <= 3 {
                assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
                scene.env.clock.advance(DAY);
            } else {
                pass_time(&h, DAY).await;
                h.close().await;
            }
        }
        let made = shape(&loads);
        let its = made.iter().filter(|(on, ..)| *on == at).count();
        assert_eq!(its, 3, "{at}: {made:?}");
        assert!(scene.env.consults().is_empty(), "{at}");
        assert_eq!(scene.env.trials(), [], "{at}");
        assert_eq!(co_on(&scene), [-5, -5], "{at}");
    }
}

// The hardware fails in it.

/// Why the model was asked, but for the questions whose time had come.
fn asked_over(scene: &Scene) -> Vec<Vec<ConsultReason>> {
    let reasons = scene.env.consults().into_iter().map(|c| c.reasons);
    reasons
        .filter(|r| *r != [ConsultReason::Scheduled])
        .collect()
}

async fn crashed(mut scene: Scene, at: i32) -> Scene {
    fault_at(&scene, at, RunFault::Crash, 1);
    let ended = run_until_crash(scene.spawn()).await;
    assert_eq!(ended, ExecOutcome::MachineCrashed);
    scene.hwd = restart_real_hwd(scene.hwd, scene.env.dir.path(), RealHwdOptions::default()).await;
    scene.bench.set_cpu(scene.hwd.cpu.clone());
    scene.bench.set_boot("boot-after");
    scene
}

#[tokio::test]
async fn a_crash_at_factory_core_values_blames_none_that_is_kept_and_is_told_once() {
    let scene = crashed(done().await, 0).await;
    let loads = note_loads(&scene);
    let h = scene.spawn();
    pass_time(&h, 3 * DAY).await;
    let text = h.status.borrow().kept_gain.clone().unwrap();
    h.close().await;
    assert!(text.contains("could not be measured"), "{text}");
    assert_eq!(scene.env.trials(), []);
    assert_eq!(co_on(&scene), [-5, -5]);
    let session = scene.env.session();
    assert!(session.owed_step_backs.is_empty());
    // It was no measurement for a limit trial.
    assert!(session.speed.factory_failures.is_empty());
    assert!(!session.limit_trials_stopped);
    assert_eq!(asked_over(&scene), [[ConsultReason::Crash]]);
    assert!(shape(&loads).is_empty());
}

/// A boost kept above factory stays on meanwhile and may be what crashed.
#[tokio::test]
async fn a_raised_boost_is_stepped_back_after_a_crash_in_it() {
    let scene = done().await;
    let raised = scene.lkg(REAL_BOOST).await + 25;
    keep_real_step(&scene.hwd, &[(REAL_BOOST, raised)]).await;
    monitoring(&scene, |_| ()).await;
    let scene = crashed(scene, 0).await;
    scene.back();
    let h = scene.spawn();
    wait_for(|| {
        scene
            .outcomes(REAL_BOOST, raised)
            .contains(&TrialOutcome::Crashed)
    })
    .await;
    wait_for(|| scene.hwd.cpu.value_of(REAL_BOOST) == raised - 25).await;
    h.close().await;
    assert_eq!(co_on(&scene), [-5, -5]);
}

#[tokio::test]
async fn a_crash_at_the_kept_values_steps_them_back() {
    let scene = crashed(done().await, -5).await;
    let h = scene.spawn();
    wait_for(|| scene.outcomes(&co(1), -5).contains(&TrialOutcome::Crashed)).await;
    wait_for(|| co_on(&scene) == [-4, -4]).await;
    // Other values are kept now.
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    assert_eq!(gain(&scene).of[&id(&co(1))], -4);
}

#[tokio::test]
async fn an_error_in_it_is_handled_as_everywhere_else() {
    // Of a core that is not tuned: on a tuned one it may still be of the value
    // that was on a moment ago.
    let mce = |scene: &Scene| {
        let at = scene.env.clock.now_unix_ms() + 1000;
        RunFault::Kernel(mce_at(3, at))
    };
    let wrong = RunFault::Mismatch {
        count: 1,
        cpus: vec![1],
    };
    // At factory: nothing kept is to blame, and it is told once.
    for fault in [Some(wrong.clone()), None] {
        let scene = done().await;
        let fault = fault.unwrap_or_else(|| mce(&scene));
        fault_at(&scene, 0, fault, 1);
        let loads = note_loads(&scene);
        let h = scene.spawn();
        pass_time(&h, 3 * DAY).await;
        h.close().await;
        assert_eq!(shape(&loads).len(), 1);
        assert_eq!(scene.env.trials(), []);
        assert_eq!(co_on(&scene), [-5, -5]);
        assert_eq!(asked_over(&scene), [[ConsultReason::ErrorEvent]]);
        assert!(scene.env.session().speed.factory_failures.is_empty());
    }
    // At the kept values: the core that is named is stepped back.
    let scene = done().await;
    fault_at(&scene, -5, wrong, 1);
    let h = scene.spawn();
    wait_for(|| co_on(&scene) == [-4, -5]).await;
    h.close().await;
    assert!(
        scene
            .outcomes(&co(1), -5)
            .contains(&TrialOutcome::ComputeMismatch)
    );
}

/// At factory nothing kept is to blame for it, and it is only a try that
/// failed. At the kept values it is one of the re-test.
#[tokio::test]
async fn a_load_that_crashes_in_it_fails_a_try_or_steps_its_core_back() {
    let crash = RunFault::LoadCrash(Some(1), Vec::new());
    let scene = done().await;
    fault_at(&scene, 0, crash.clone(), 1);
    let loads = note_loads(&scene);
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    // The whole pair again, after the one load that crashed.
    let mut made = vec![(0, ALL, None)];
    made.extend(whole());
    assert_eq!(shape(&loads), made);
    assert_eq!(scene.env.trials(), []);
    assert_eq!(co_on(&scene), [-5, -5]);
    assert_eq!(asked_over(&scene), Vec::<Vec<ConsultReason>>::new());

    // One that crashes each time is given up like any other failure.
    let scene = done().await;
    fault_at(&scene, 0, crash.clone(), usize::MAX);
    let loads = note_loads(&scene);
    let h = scene.spawn();
    pass_time(&h, 3 * DAY).await;
    h.close().await;
    assert_eq!(shape(&loads).len(), 3);
    assert_eq!(gain(&scene).result, None);
    assert_eq!(co_on(&scene), [-5, -5]);

    let scene = done().await;
    fault_at(&scene, -5, crash, 1);
    let h = scene.spawn();
    wait_for(|| co_on(&scene) == [-4, -5]).await;
    h.close().await;
    let outcomes = scene.outcomes(&co(1), -5);
    assert!(
        outcomes.contains(&TrialOutcome::LoadCrashed),
        "{outcomes:?}"
    );

    // Without a core, or on one that is not tuned: each of them, once.
    for cpu in [None, Some(3)] {
        let scene = done().await;
        fault_at(&scene, -5, RunFault::LoadCrash(cpu, Vec::new()), 1);
        let h = scene.spawn();
        wait_for(|| co_on(&scene) == [-4, -4]).await;
        pass_time(&h, DAY).await;
        h.close().await;
        assert_eq!(co_on(&scene), [-4, -4]);
        assert!(scene.env.session().owed_step_backs.is_empty());
    }
}

/// Where the load fails on such a core for as long as anything is kept, each
/// question comes with a step back. That ends where the kept values are too
/// near factory to be compared with it.
#[tokio::test]
async fn a_load_that_always_fails_on_a_core_at_factory_is_no_endless_question() {
    for retest in [false, true] {
        let scene = done_with(EN, |s| s.co_recheck = retest).await;
        scene.bench.on_fault(Box::new(|_, run, cpu| {
            let kept = [1, 2].iter().any(|&n| cpu.value_of(&co(n)) != 0);
            (run.load && kept).then(|| RunFault::LoadCrash(Some(3), Vec::new()))
        }));
        let loads = note_loads(&scene);
        let told = || {
            let asked = asked_over(&scene);
            let of_it = asked
                .iter()
                .filter(|r| r.contains(&ConsultReason::ErrorEvent));
            of_it.count()
        };
        let h = scene.spawn();
        pass_time(&h, 3 * DAY).await;
        assert_eq!(co_on(&scene), [-1, -1], "{retest}");
        let (asked, made) = (told(), loads.lock().unwrap().len());
        assert!((1..=4).contains(&asked), "{retest}: {asked}");
        pass_time(&h, 30 * DAY).await;
        h.close().await;
        assert_eq!((told(), loads.lock().unwrap().len()), (asked, made));
        assert_eq!(co_on(&scene), [-1, -1], "{retest}");
        assert!(!scene.env.session().co_recheck);
    }
}

#[tokio::test]
async fn an_overheat_in_it_is_told_once_and_ends_it() {
    let scene = done().await;
    let (hwd, mut hot) = (scene.hwd.hwd.clone(), true);
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        if run.load && cpu.value_of(&co(1)) == 0 && std::mem::take(&mut hot) {
            cpu.set_metric("cpu.temp_c", 99.0);
            locked(&hwd).tick(std::time::Instant::now());
            cpu.set_metric("cpu.temp_c", 55.0);
        }
        None
    }));
    let h = scene.spawn();
    pass_time(&h, 3 * DAY).await;
    h.close().await;
    let over = asked_over(&scene);
    assert_eq!(over.len(), 1, "{over:?}");
    assert!(over[0].contains(&ConsultReason::Thermal), "{over:?}");
    assert_eq!(gain(&scene).result, None);
    assert_eq!(scene.env.trials(), []);
    assert_eq!(co_on(&scene), [-5, -5]);
    assert!(scene.env.session().speed.factory_failures.is_empty());
}

/// A fan kept slower than factory may be too slow for the CPU at factory.
#[tokio::test]
async fn nothing_is_measured_with_a_slow_fan() {
    let scene = Scene::with_fan(TestMode::IdleOnly, &[&co(1), FAN], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(&co(1), -5)]).await;
    keep_real_step(&scene.hwd, &[(FAN, 140)]).await;
    monitoring(&scene, |_| ()).await;
    show(&scene, BETTER);
    scene.away();
    let loads = note_loads(&scene);
    let h = scene.spawn();
    passes_calmly(&scene, &h, "slow fan").await;
    pass_time(&h, DAY).await;
    let text = h.status.borrow().kept_gain.clone().unwrap();
    assert!(text.contains("while a fan is kept slower"), "{text}");
    assert_stands(&h, GainStage::NotMeasured, "fan", "slow fan");
    assert!(shape(&loads).is_empty());
    // It is measured once the fan is not slower any more.
    let back = [KnobChange {
        knob: id(FAN),
        value: 150,
    }];
    {
        let mut core = locked(&scene.hwd.hwd);
        core.apply_candidate(&back, std::time::Instant::now())
            .unwrap();
        core.promote_candidate(std::time::Instant::now()).unwrap();
    }
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
}

/// The candidate of the measurement holds core values alone.
#[tokio::test]
async fn only_the_core_values_go_to_factory() {
    let scene = done().await;
    let h = scene.spawn();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
    let events = locked(&scene.hwd.hwd).events_since(0);
    let applied: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::CandidateApplied { values } => Some(values.clone()),
            _ => None,
        })
        .collect();
    let expected = [(id(&co(1)), 0), (id(&co(2)), 0)];
    assert_eq!(applied.last().unwrap(), &expected.into());
}

// It waits: without a loop that does not pause, and saying what for.

/// [`done`] by a brain that has seen what is kept, with the user still there.
async fn seen() -> Scene {
    let scene = done().await;
    scene.back();
    let h = scene.spawn();
    wait_for(|| !scene.env.session().co_seen.is_empty()).await;
    h.close().await;
    scene.away();
    scene
}

/// Somebody else tries a value out.
fn try_by_hand(scene: &Scene) {
    locked(&scene.hwd.hwd)
        .apply_candidate(&[change(REAL_PPT, 850)], std::time::Instant::now())
        .unwrap();
}

/// Lets half a day pass. The clock goes on only while the brain sleeps, and
/// each of its rounds asks the daemon.
async fn passes_calmly(scene: &Scene, h: &ExecHarness, case: &str) {
    let before = scene.client.count("status");
    pass_time(h, 12 * HOUR).await;
    // A look every five minutes, or a try every ten seconds where the
    // re-test cannot begin.
    let asked = scene.client.count("status") - before;
    assert!((1..5000).contains(&asked), "{case}: {asked}");
}

#[tokio::test]
async fn the_brain_pauses_while_somebody_else_tries_a_value_out() {
    let scene = seen().await;
    try_by_hand(&scene);
    let loads = note_loads(&scene);
    let h = scene.spawn();
    passes_calmly(&scene, &h, "by hand").await;
    assert!(shape(&loads).is_empty());
    assert_eq!(scene.hwd.cpu.value_of(REAL_PPT), 850);
    // It is made once the other one is done.
    locked(&scene.hwd.hwd)
        .revert_to_lkg(RevertReason::Requested)
        .unwrap();
    wait_for(|| gain(&scene).result.is_some()).await;
    h.close().await;
}

#[tokio::test]
async fn the_brain_pauses_whatever_keeps_the_gain_from_being_measured() {
    let cases = [
        "no lock",
        "silent lock",
        "no answer",
        "no core",
        "no log",
        "cut",
        "failed",
        "retest first",
        "stopped",
    ];
    for case in cases {
        let mut scene = seen().await;
        match case {
            "no lock" => scene.lock = Some(Arc::new(BrokenAwake)),
            "silent lock" => scene.lock = Some(Arc::new(SilentAwake)),
            "no answer" => scene.client.set_failing("knobs", true),
            "no core" => scene.client.hide_knob(&co(1)),
            "no log" => scene.bench.on_log(Box::new(|_| true)),
            "cut" => fault_at(
                &scene,
                0,
                RunFault::Cut(Interrupt::UserReturned),
                usize::MAX,
            ),
            "failed" => fault_at(&scene, 0, RunFault::Error("no bench".into()), usize::MAX),
            "retest first" => {
                let mut session = scene.env.session();
                session.co_recheck = true;
                scene.save(&session);
                scene.lock = Some(Arc::new(BrokenAwake));
            }
            _ => {}
        }
        let h = scene.spawn();
        if case == "stopped" {
            h.commands.send(Command::Stop).await.unwrap();
            wait_for(|| h.status.borrow().stage == Stage::Stopped).await;
            // It waits for a command and for nothing else.
            let asked = scene.client.count("status");
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(scene.client.count("status"), asked);
        } else {
            passes_calmly(&scene, &h, case).await;
        }
        h.close().await;
        assert_eq!(gain(&scene).result, None, "{case}");
        assert_eq!(co_on(&scene), [-5, -5], "{case}");
    }
}

// What the status says of it.

fn stands(h: &ExecHarness) -> GainMeasurement {
    let told = h.status.borrow().gain_measurement.clone();
    told.expect("core values are kept")
}

/// How it stands, with a word of the reason.
#[track_caller]
fn assert_stands(h: &ExecHarness, state: GainStage, word: &str, case: &str) {
    let told = stands(h);
    assert_eq!(told.state, state, "{case}: {told:?}");
    let reason = told.reason.unwrap_or_default();
    assert!(reason.contains(word), "{case}: {reason}");
    assert_eq!(reason.is_empty(), word.is_empty(), "{case}: {reason}");
    assert_eq!(
        told.not_before_ms.is_some(),
        state == GainStage::PutOff,
        "{case}"
    );
}

#[tokio::test]
async fn the_status_says_when_it_comes_that_it_runs_and_until_when_it_is_put_off() {
    let mut scene = seen().await;
    scene.back();
    // No look falls on the end of the pause.
    scene.looks = Some(Duration::from_secs(7 * 60));
    let h = scene.spawn();
    wait_for(|| h.status.borrow().gain_measurement.is_some()).await;
    assert_stands(&h, GainStage::Due, "", "the user is there");
    let begun = Arc::new(Mutex::new(Vec::new()));
    let (log, status, clock) = (begun.clone(), h.status.clone(), h.clock.clone());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load {
            let told = status.borrow().gain_measurement.clone().unwrap();
            log.lock().unwrap().push((told, clock.now_unix_ms()));
        }
    }));
    // The first run is cut by the user, who leaves again at once.
    fault_at(&scene, 0, RunFault::Cut(Interrupt::UserReturned), 1);
    scene.away();
    wait_for(|| stands(&h).state == GainStage::PutOff).await;
    assert_stands(&h, GainStage::PutOff, "was used", "cut");
    let again = stands(&h).not_before_ms.unwrap();
    assert_eq!(again, gain(&scene).not_before_ms);
    wait_for(|| stands(&h).state == GainStage::Measured).await;
    assert_stands(&h, GainStage::Measured, "", "measured");
    h.close().await;
    let begun = begun.lock().unwrap().clone();
    assert!(
        begun
            .iter()
            .all(|(told, _)| told.state == GainStage::Running)
    );
    // It keeps the time that it named.
    let (first, second) = (begun[0].1, begun[1].1);
    let pause = again - first;
    assert!((30 * 60_000..=31 * 60_000).contains(&pause), "{pause}");
    assert!(
        (again..again + 60_000).contains(&second),
        "{again} {second}"
    );
}

/// What keeps it from being begun is tried a few times, and then it is said to
/// be the end of it.
#[tokio::test]
async fn a_measurement_that_can_never_begin_is_given_up_with_the_reason() {
    for (case, word) in [
        ("no lock", "kept awake"),
        ("silent lock", "kept awake"),
        ("no answer", "did not answer"),
        ("no core", "not offered"),
        ("no log", "log"),
    ] {
        let mut scene = seen().await;
        match case {
            "no lock" => scene.lock = Some(Arc::new(BrokenAwake)),
            "silent lock" => scene.lock = Some(Arc::new(SilentAwake)),
            "no answer" => scene.client.set_failing("knobs", true),
            "no core" => scene.client.hide_knob(&co(1)),
            _ => scene.bench.on_log(Box::new(|_| true)),
        }
        let loads = note_loads(&scene);
        let h = scene.spawn();
        wait_for(|| stands(&h).state == GainStage::PutOff).await;
        assert_stands(&h, GainStage::PutOff, word, case);
        assert_eq!(h.status.borrow().kept_gain, None, "{case}");
        pass_time(&h, 12 * HOUR).await;
        assert_stands(&h, GainStage::NotMeasured, word, case);
        let text = h.status.borrow().kept_gain.clone().unwrap();
        assert!(text.contains("could not be measured. "), "{case}: {text}");
        assert!(text.contains(word), "{case}: {text}");
        h.close().await;
        assert!(shape(&loads).is_empty(), "{case}");
        assert!(scene.env.consults().is_empty(), "{case}");
        // Other values are another matter.
        scene.client.show_hidden_knob();
        scene.client.set_failing("knobs", false);
        scene.lock = None;
        scene.bench.on_log(Box::new(|_| false));
        keep_real_step(&scene.hwd, &[(&co(2), -10)]).await;
        let h = scene.spawn();
        wait_for(|| gain(&scene).result.is_some()).await;
        h.close().await;
    }
}

#[tokio::test]
async fn the_status_says_why_it_ended_without_a_result() {
    for (fault, word) in [
        (RunFault::Error("no bench".into()), "without a result"),
        (
            RunFault::Mismatch {
                count: 1,
                cpus: vec![1],
            },
            "error",
        ),
    ] {
        let scene = seen().await;
        fault_at(&scene, 0, fault, usize::MAX);
        let h = scene.spawn();
        wait_for(|| stands(&h).state == GainStage::NotMeasured).await;
        assert_stands(&h, GainStage::NotMeasured, word, word);
        let text = h.status.borrow().kept_gain.clone().unwrap();
        assert!(text.contains(word), "{text}");
        h.close().await;
    }
}

#[tokio::test]
async fn the_status_says_what_goes_before_it() {
    for (case, word) in [
        ("by hand", "somebody else"),
        ("question", "asked first"),
        ("retest", "tested again first"),
        ("open phase", "plan"),
        ("stopped", "stopped"),
    ] {
        let scene = seen().await;
        scene.back();
        let mut session = scene.env.session();
        match case {
            "by hand" => try_by_hand(&scene),
            "question" => {
                session.next_consult_minutes = Some(5);
                session.last_consult_ms = scene.env.clock.now_unix_ms();
            }
            "retest" => session.co_recheck = true,
            "open phase" => {
                session.phase_index = 0;
                session.next_consult_minutes = Some(1000);
            }
            _ => session.user_stopped = true,
        }
        scene.save(&session);
        let h = scene.spawn();
        wait_for(|| h.status.borrow().gain_measurement.is_some()).await;
        wait_for(|| stands(&h).state != GainStage::Due).await;
        assert_stands(&h, GainStage::Waits, word, case);
        h.close().await;
    }
}

#[tokio::test]
async fn the_status_says_nothing_of_it_where_no_core_value_is_kept() {
    let scene = Scene::new(TestMode::IdleOnly, &[&co(1), &co(2)], Vec::new()).await;
    monitoring(&scene, |_| ()).await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert_eq!(h.status.borrow().gain_measurement, None);
    h.close().await;
}

#[tokio::test]
async fn the_status_says_that_it_is_not_measured_where_nobody_is_seen_to_leave() {
    let mut scene = seen().await;
    scene.gate = false;
    let loads = note_loads(&scene);
    let h = scene.spawn();
    passes_calmly(&scene, &h, "no gate").await;
    assert_stands(&h, GainStage::NotMeasured, "when you are away", "no gate");
    assert_eq!(h.status.borrow().kept_gain, None);
    h.close().await;
    assert!(shape(&loads).is_empty());
}
