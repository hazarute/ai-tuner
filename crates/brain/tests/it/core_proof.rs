//! What a curve-optimizer value has to pass on real hardware before it is
//! kept, whatever loads the plan names.

use std::collections::BTreeMap;

use aituner_ai::{
    ConsultReason, FinishedLoad, Lang, NotOnRecord, PassedLoads, RejectReason, TrialOutcome,
    TrialRecord,
};
use aituner_brain::{BenchRun, Interrupt, PendingTrial};
use aituner_schema::{Goal, PatternKind, Stage, TestMode, TrialMinutes};

use crate::executor::{START_MS, until};
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::monitor::mce_at;
use crate::pauses::Waited;
use crate::support::{REAL_BOOST, REAL_CO_CORES, REAL_PPT, RunFault};

const LIGHT: PatternKind = PatternKind::CpuSingleCoreLight;
const HEAVY: PatternKind = PatternKind::CpuSingleCoreHeavy;
const CHANGES: PatternKind = PatternKind::CpuTransitions;
const ALL: PatternKind = PatternKind::CpuAllCoreHeavy;

const LIGHT_EACH: &str = r#"{"kind":"cpu_single_core_light","core":"each","minutes":1}"#;
const ALL_CORES: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

/// A load as kind, CPU, period and minutes.
type Load = (PatternKind, Option<u32>, Option<u64>, u64);

fn load_of(run: &BenchRun) -> Load {
    let minutes = run.duration.as_secs() / 60;
    (run.kind, run.cpu, run.period_ms, minutes)
}

/// The runs of the phase that were begun.
fn loads(scene: &Scene) -> Vec<Load> {
    let runs = scene.bench.runs();
    let of_phase = runs.iter().filter(|r| r.load && r.phase_id == "p1");
    of_phase.map(load_of).collect()
}

/// What the program asks for, written out: the plan has no say in it.
fn asked_for(cores: &[u8]) -> Vec<Load> {
    let mut all = Vec::new();
    for &core in cores {
        let cpu = Some(u32::from(core));
        all.push((LIGHT, cpu, None, 3));
        all.push((HEAVY, cpu, None, 3));
        all.push((CHANGES, cpu, Some(2000), 2));
    }
    all.push((ALL, None, None, 5));
    all
}

fn sorted(mut loads: Vec<Load>) -> Vec<Load> {
    loads
        .sort_by_key(|(kind, cpu, period, minutes)| (format!("{kind:?}"), *cpu, *period, *minutes));
    loads
}

/// A saved trial of -5 on each of `cores`, in a phase that runs `patterns`.
pub(crate) async fn trial_of(cores: &[u8], patterns: &str) -> Scene {
    let names: Vec<String> = cores.iter().map(|&n| co(n)).collect();
    let knobs: Vec<&str> = names.iter().map(String::as_str).collect();
    let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, patterns).await;
    session.trial = Some(PendingTrial {
        limit_trial: false,
        changes: knobs.iter().map(|knob| change(knob, -5)).collect(),
        base: knobs.iter().map(|knob| (id(knob), 0)).collect(),
        ..waiting_ppt_trial()
    });
    scene.save(&session);
    scene
}

/// Plays the trial of `scene` until each of `cores` has an outcome.
pub(crate) async fn judged(scene: &Scene, cores: &[u8]) {
    scene.away();
    let h = scene.spawn();
    wait_for(|| {
        cores
            .iter()
            .all(|&n| !scene.outcomes(&co(n), -5).is_empty())
    })
    .await;
    h.close().await;
}

#[tokio::test]
async fn every_plan_runs_the_same_loads_on_every_changed_core() {
    let light_one = r#"{"kind":"cpu_single_core_light","core":3,"minutes":1}"#;
    for (cores, patterns) in [
        (&ALL_CORES[..], LIGHT_EACH),
        (&ALL_CORES[..], ALL_CORE),
        (&[3][..], light_one),
        (&[2, 5][..], ALL_CORE),
    ] {
        let scene = trial_of(cores, patterns).await;
        judged(&scene, cores).await;
        let made = loads(&scene);
        assert_eq!(sorted(made.clone()), sorted(asked_for(cores)), "{patterns}");
        // A weak core is named before a load that may name none.
        assert_eq!(made.last().map(|l| l.0), Some(ALL), "{patterns}");
        for &n in cores {
            assert!(scene.passed(&co(n), -5), "{patterns}: core {n}");
            assert_eq!(scene.lkg(&co(n)).await, -5, "{patterns}: core {n}");
        }
    }
}

#[tokio::test]
async fn eight_cores_take_69_minutes_when_the_plan_asks_for_no_more() {
    assert_eq!(REAL_CO_CORES, 8);
    let scene = trial_of(&ALL_CORES, LIGHT_EACH).await;
    judged(&scene, &ALL_CORES).await;
    let minutes: u64 = loads(&scene).iter().map(|l| l.3).sum();
    println!("total test minutes for 8 cores: {minutes}");
    assert_eq!(minutes, 69);
}

/// A pattern that the plan has is made longer and not made twice; what is long
/// enough, of another kind or of another core stays as it is.
#[tokio::test]
async fn what_the_plan_has_counts_toward_what_is_asked() {
    let one = Some(1);
    let cases = [
        // Longer than asked for.
        (
            r#"{"kind":"cpu_single_core_light","core":1,"minutes":7},
               {"kind":"cpu_all_core_heavy","minutes":9}"#,
            vec![
                (LIGHT, one, None, 7),
                (HEAVY, one, None, 3),
                (CHANGES, one, Some(2000), 2),
                (ALL, None, None, 9),
            ],
        ),
        // Several of a kind reach it together.
        (
            r#"{"kind":"cpu_single_core_heavy","core":1,"minutes":1},
               {"kind":"cpu_single_core_heavy","core":1,"minutes":1},
               {"kind":"cpu_all_core_heavy","minutes":2},
               {"kind":"cpu_all_core_heavy","minutes":3}"#,
            vec![
                (LIGHT, one, None, 3),
                (HEAVY, one, None, 1),
                (HEAVY, one, None, 2),
                (CHANGES, one, Some(2000), 2),
                (ALL, None, None, 2),
                (ALL, None, None, 3),
            ],
        ),
        // Load and rest by turns of another length is another test. The load
        // on a core that is not changed stays, as short as it is.
        (
            r#"{"kind":"cpu_transitions","core":1,"period_ms":500,"minutes":4},
               {"kind":"cpu_transitions","core":1,"period_ms":2000,"minutes":1},
               {"kind":"cpu_single_core_light","core":4,"minutes":1}"#,
            vec![
                (LIGHT, one, None, 3),
                (HEAVY, one, None, 3),
                (CHANGES, one, Some(500), 4),
                (CHANGES, one, Some(2000), 2),
                (LIGHT, Some(4), None, 1),
                (ALL, None, None, 5),
            ],
        ),
    ];
    for (patterns, expected) in cases {
        let scene = trial_of(&[1], patterns).await;
        judged(&scene, &[1]).await;
        let made = loads(&scene);
        assert_eq!(sorted(made.clone()), sorted(expected), "{patterns}");
        let first_all = made.iter().position(|l| l.0 == ALL).unwrap();
        assert!(made[first_all..].iter().all(|l| l.0 == ALL), "{made:?}");
    }
}

#[tokio::test]
async fn an_idle_pattern_of_the_plan_stays() {
    let idle = r#"{"kind":"idle","minutes":2}"#;
    let scene = trial_of(&[1], &[idle, LIGHT_EACH].join(",")).await;
    judged(&scene, &[1]).await;
    let runs = scene.bench.runs();
    let of_phase = runs.iter().filter(|r| r.phase_id == "p1").map(load_of);
    let of_phase: Vec<Load> = of_phase.collect();
    let idle = of_phase.iter().filter(|l| l.0 == PatternKind::Idle);
    assert_eq!(idle.map(|l| l.3).collect::<Vec<_>>(), [2], "{of_phase:?}");
    assert!(of_phase.contains(&(HEAVY, Some(1), None, 3)));
}

/// A failure in a run that only the program asked for.
#[tokio::test]
async fn a_failure_in_an_added_run_prevents_the_promote() {
    for kind in [HEAVY, CHANGES] {
        let scene = trial_of(&[1, 2], LIGHT_EACH).await;
        scene.bench.on_fault(Box::new(move |_, run, _| {
            (run.kind == kind && run.cpu == Some(2)).then(|| RunFault::Mismatch {
                count: 1,
                cpus: vec![2],
            })
        }));
        judged(&scene, &[1, 2]).await;
        assert!(!scene.passed(&co(2), -5), "{kind:?}");
        assert_eq!(scene.lkg(&co(2)).await, 0, "{kind:?}");
        assert_eq!(scene.lkg(&co(1)).await, 0, "{kind:?}");
    }
}

/// The rule for who is blamed is that of every trial: each value that was
/// moved away from factory in it failed, whichever core the error names.
#[tokio::test]
async fn a_failure_in_the_added_all_core_run_is_blamed_as_in_one_of_the_plan() {
    let mut seen = Vec::new();
    for patterns in [LIGHT_EACH, ALL_CORE] {
        let scene = trial_of(&ALL_CORES, patterns).await;
        let clock = scene.env.clock.clone();
        scene.bench.on_fault(Box::new(move |_, run, _| {
            (run.kind == ALL).then(|| {
                let at = aituner_brain::Clock::now_unix_ms(&*clock);
                RunFault::Kernel(mce_at(3, at))
            })
        }));
        judged(&scene, &ALL_CORES).await;
        let outcomes: BTreeMap<u8, Vec<TrialOutcome>> = ALL_CORES
            .iter()
            .map(|&n| (n, scene.outcomes(&co(n), -5)))
            .collect();
        for n in ALL_CORES {
            assert_eq!(scene.lkg(&co(n)).await, 0, "{patterns}: core {n}");
            assert_eq!(outcomes[&n], [TrialOutcome::Mce], "{patterns}: core {n}");
        }
        seen.push(outcomes);
    }
    assert_eq!(seen[0], seen[1]);
}

/// The added run on all cores loads every core there is, and still says
/// nothing for a plan that has no load on the changed one.
#[tokio::test]
async fn a_plan_without_a_load_on_the_changed_core_is_still_refused() {
    let other = r#"{"kind":"cpu_single_core_light","core":4,"minutes":1}"#;
    for (core, layout, reason) in [
        (1, 8, RejectReason::NoLoadOnCore),
        (7, 6, RejectReason::CannotLoadCore),
    ] {
        let mut scene = trial_of(&[core], other).await;
        scene.layout.truncate(layout);
        scene.away();
        let h = scene.spawn();
        wait_for(|| !scene.env.consults().is_empty()).await;
        h.close().await;
        assert_eq!(scene.applies(), 0, "{reason:?}");
        let asked = scene.env.consults();
        assert_eq!(refused_as(&asked[0], &co(core), -5), Some(reason));
    }
}

/// The light load that the program adds for the core is none that the plan
/// tests a raise of the clock with.
#[tokio::test]
async fn an_added_light_load_does_not_stand_for_the_test_of_a_boost_step() {
    let core = co(1);
    let scene = trial_of(&[1], ALL_CORE).await;
    let mut session = scene.session(&[&core, REAL_BOOST], ALL_CORE).await;
    let raise = 5575;
    session.trial = Some(PendingTrial {
        limit_trial: false,
        changes: vec![change(&core, -5), change(REAL_BOOST, raise)],
        base: [(id(&core), 0), (id(REAL_BOOST), raise - 25)].into(),
        ..waiting_ppt_trial()
    });
    scene.save(&session);
    scene.away();
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    h.close().await;
    assert!(!scene.passed(REAL_BOOST, raise));
    let asked = scene.env.consults();
    let refused = refused_as(&asked[0], REAL_BOOST, raise);
    assert_eq!(refused, Some(RejectReason::BoostNeedsTestLoad));
}

/// The pauses are long enough for the runs on one core and too short for the
/// one on all cores. The plan cannot make that one shorter, so nobody is asked
/// over it, and a longer pause has only that one left.
#[tokio::test]
async fn the_added_runs_are_kept_over_the_returns_of_the_user() {
    let mut scene = trial_of(
        &[1],
        r#"{"kind":"cpu_single_core_light","core":1,"minutes":1}"#,
    )
    .await;
    let short = Waited::new(&mut scene, (20, 24));
    short.hours(&scene, 12).await;
    assert!(!scene.passed(&co(1), -5));
    let single: Vec<Load> = asked_for(&[1]).into_iter().filter(|l| l.0 != ALL).collect();
    let made: Vec<Load> = short.finished.at(1000).iter().map(load_of).collect();
    assert_eq!(sorted(made), sorted(single));
    let asked = scene.env.consults();
    let over_it = |r: &ConsultReason| *r == ConsultReason::Interrupted;
    assert!(
        asked.iter().all(|c| !c.reasons.iter().any(over_it)),
        "{asked:?}"
    );

    let long = Waited::new(&mut scene, (20, 40));
    long.hours_until(&scene, 6, || scene.passed(&co(1), -5))
        .await;
    assert!(scene.passed(&co(1), -5), "{:?}", scene.env.trials());
    let made: Vec<Load> = long.finished.at(1000).iter().map(load_of).collect();
    assert_eq!(made, [(ALL, None, None, 5)]);
}

/// The figures are those of the runs that are made, the added ones too, and
/// what was finished before the user came back stays in them.
#[tokio::test]
async fn the_status_says_how_many_minutes_of_the_trial_are_finished() {
    let scene = trial_of(&ALL_CORES, LIGHT_EACH).await;
    scene.bench.on_fault(Box::new(|index, _, _| {
        (index == 6).then_some(RunFault::Cut(Interrupt::UserReturned))
    }));
    let mut h = scene.spawn();
    // It is known before the first test.
    let minutes = |planned, finished| Some(TrialMinutes { planned, finished });
    until(&mut h, |s| s.trial_minutes == minutes(69, 0)).await;
    scene.away();
    wait_for(|| scene.bench.runs().len() >= 7).await;
    scene.back();
    let finished: u64 = loads(&scene)[..6].iter().map(|l| l.3).sum();
    let finished = u32::try_from(finished).unwrap();
    until(&mut h, |s| s.trial_minutes == minutes(69, finished)).await;
    assert!((1..69).contains(&finished), "{finished}");
    scene.away();
    // Each finished run is told of while the tests go on.
    until(&mut h, |s| {
        let more = |m: TrialMinutes| m.finished > finished && m.planned == 69;
        s.stage == Stage::Testing && s.trial_minutes.is_some_and(more)
    })
    .await;
    wait_for(|| scene.passed(&co(7), -5)).await;
    until(&mut h, |s| s.trial_minutes.is_none()).await;
    h.close().await;
}

/// The program was ended between two added runs: what was finished is not made
/// again, and what was not is not left out.
#[tokio::test]
async fn the_added_runs_are_kept_over_a_restart_of_the_program() {
    let scene = trial_of(&[1], ALL_CORE).await;
    scene.bench.on_fault(Box::new(|index, _, _| {
        (index == 2).then_some(RunFault::Cut(Interrupt::UserReturned))
    }));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.bench.runs().len() >= 3).await;
    h.close().await;
    let h = scene.spawn();
    wait_for(|| scene.passed(&co(1), -5)).await;
    h.close().await;
    let mut expected = asked_for(&[1]);
    // The one that was cut.
    expected.push((CHANGES, Some(1), Some(2000), 2));
    assert_eq!(sorted(loads(&scene)), sorted(expected));
}

// What is on record of the loads.

fn finished(loads: &[(PatternKind, Option<u64>, u32)]) -> Option<PassedLoads> {
    let loads = loads
        .iter()
        .map(|&(kind, period_ms, minutes)| FinishedLoad {
            kind,
            period_ms,
            minutes,
        });
    Some(PassedLoads::Finished(loads.collect()))
}

/// The loads on record for the pass of `value` on core `n`.
fn on_record(scene: &Scene, n: u8, value: i32) -> Option<PassedLoads> {
    let trials = scene.env.trials();
    let mut passed = trials
        .iter()
        .filter(|t| t.knob == id(&co(n)) && t.value == value && t.outcome == TrialOutcome::Passed);
    let row = passed.next().expect("it passed");
    assert!(passed.next().is_none(), "{trials:?}");
    row.loads.clone()
}

/// Several patterns of a kind add up, those of another core do not count, and
/// neither does a run that the user cut.
#[tokio::test]
async fn a_passed_core_value_keeps_the_loads_it_finished() {
    let patterns = r#"{"kind":"cpu_single_core_heavy","core":1,"minutes":2},
        {"kind":"cpu_single_core_heavy","core":1,"minutes":2},
        {"kind":"cpu_transitions","core":2,"period_ms":500,"minutes":4},
        {"kind":"cpu_single_core_light","core":6,"minutes":9},
        {"kind":"idle","minutes":3}"#;
    let mut scene = trial_of(&[1, 2], patterns).await;
    let waited = Waited::new(&mut scene, (20, 30));
    let passed = || scene.passed(&co(2), -5);
    waited.hours_until(&scene, 12, passed).await;
    assert!(passed(), "{:?}", scene.env.trials());
    assert!(!scene.outcomes(&co(1), -5).is_empty());
    let cut = scene.outcomes(&co(1), -5);
    assert!(cut.contains(&TrialOutcome::Interrupted), "{cut:?}");
    let expected = [
        finished(&[
            (LIGHT, None, 3),
            (HEAVY, None, 4),
            (CHANGES, Some(2000), 2),
            (ALL, None, 5),
        ]),
        finished(&[
            (LIGHT, None, 3),
            (HEAVY, None, 3),
            (CHANGES, Some(500), 4),
            (CHANGES, Some(2000), 2),
            (ALL, None, 5),
        ]),
    ];
    assert_eq!(on_record(&scene, 1, -5), expected[0]);
    assert_eq!(on_record(&scene, 2, -5), expected[1]);
    // Only a pass says so.
    let trials = scene.env.trials();
    let others = trials.iter().filter(|t| t.outcome != TrialOutcome::Passed);
    assert!(others.map(|t| &t.loads).all(Option::is_none), "{trials:?}");
}

fn passed_row(knob: &str, value: i32, loads: Option<PassedLoads>) -> TrialRecord {
    TrialRecord {
        goal: Goal::HighestPerformance,
        knob: id(knob),
        value,
        outcome: TrialOutcome::Passed,
        at_unix_ms: START_MS - 10,
        measured: None,
        loads,
    }
}

/// Values of -5 on cores 1 and 2 with their loads, of -5 on core 3 that
/// passed before loads were kept, and of -4 on core 4, where only another
/// value has a record.
async fn four_kept(lang: Lang) -> Scene {
    let env = RealEnv::new(lang, scripted(Vec::new()));
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let cores = [co(1), co(2), co(3), co(4)];
    let knobs: Vec<&str> = cores.iter().map(String::as_str).collect();
    let kept = [
        (knobs[0], -5),
        (knobs[1], -5),
        (knobs[2], -5),
        (knobs[3], -4),
    ];
    keep_real_step(&hwd, &kept).await;
    let loads = finished(&[(LIGHT, None, 3), (CHANGES, Some(2000), 2), (ALL, None, 5)]);
    for (knob, value, loads) in [
        (knobs[0], -5, loads.clone()),
        (knobs[1], -5, loads.clone()),
        (knobs[2], -5, None),
        (knobs[3], -5, loads),
    ] {
        let row = passed_row(knob, value, loads);
        env.store().record_trial(&row).unwrap();
    }
    Scene::on(env, hwd, TestMode::IdleOnly, &knobs).await
}

/// The status and the first question of a brain that starts on `scene`.
async fn told(scene: &Scene) -> (Option<String>, aituner_ai::ConsultContext) {
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    let status = h.status.borrow().kept_loads.clone();
    h.close().await;
    (status, scene.env.consults()[0].clone())
}

#[tokio::test]
async fn the_status_says_which_loads_the_kept_values_passed() {
    let expected = [
        (
            Lang::En,
            "Kept Curve Optimizer values and the loads they passed, from the program's own record. \
             Core 1, 2 at -5: light load 3 min, load and rest by turns 2 min, \
             heavy load on all cores together 5 min. \
             Core 3 at -5: it is not on record which loads this value passed. \
             Core 4 at -4: it is not on record which loads this value passed.",
        ),
        (
            Lang::Tr,
            "Korunan Curve Optimizer değerleri ve geçtikleri yükler, programın kendi kaydından. \
             Çekirdek 1, 2 için -5: hafif yük 3 dk, dönüşümlü yük ve dinlenme 2 dk, \
             bütün çekirdeklerde birlikte ağır yük 5 dk. \
             Çekirdek 3 için -5: bu değerin hangi yükleri geçtiği kayıtlı değil. \
             Çekirdek 4 için -4: bu değerin hangi yükleri geçtiği kayıtlı değil.",
        ),
    ];
    for (lang, text) in expected {
        let scene = four_kept(lang).await;
        let (status, _) = told(&scene).await;
        assert_eq!(status.as_deref(), Some(text));
        // Also where the brain starts with tuning stopped.
        let mut session = scene.env.session();
        session.user_stopped = true;
        scene.save(&session);
        let h = scene.spawn();
        let status = h.status.borrow().kept_loads.clone();
        h.close().await;
        assert_eq!(status.as_deref(), Some(text));
    }
    // At factory there is nothing to say.
    let scene = Scene::new(TestMode::IdleOnly, &[&co(1)], Vec::new()).await;
    assert_eq!(told(&scene).await.0, None);
}

/// The loads of an earlier version of the program are no proof for those of
/// now, but the value was tested with loads of the program: also where it was
/// watched in use before or after that.
#[tokio::test]
async fn the_status_says_that_a_value_was_tested_with_earlier_loads() {
    let loads = || finished(&[(LIGHT, None, 3), (ALL, None, 5)]);
    let watched = || finished(&[]);
    // The records of each core, oldest first, and whether they are of now.
    let rows = [
        (1, vec![(loads(), false)]),
        (2, vec![(watched(), false), (loads(), false)]),
        (3, vec![(loads(), false), (watched(), true)]),
        (4, vec![(loads(), false), (loads(), true)]),
        (5, vec![(watched(), false)]),
    ];
    let expected = [
        (
            Lang::En,
            "Kept Curve Optimizer values and the loads they passed, from the program's own record. \
             Core 1, 2, 3 at -5: tested with the loads of an earlier version of the program, \
             not with those of now. \
             Core 4 at -5: light load 3 min, heavy load on all cores together 5 min. \
             Core 5 at -5: not tested with a load of the program; \
             it passed while the computer was in use.",
        ),
        (
            Lang::Tr,
            "Korunan Curve Optimizer değerleri ve geçtikleri yükler, programın kendi kaydından. \
             Çekirdek 1, 2, 3 için -5: programın önceki bir sürümünün yükleriyle sınandı, \
             şimdiki yüklerle sınanmadı. \
             Çekirdek 4 için -5: hafif yük 3 dk, bütün çekirdeklerde birlikte ağır yük 5 dk. \
             Çekirdek 5 için -5: programın yüküyle sınanmadı; \
             bilgisayar kullanılırken izlenerek geçti.",
        ),
    ];
    for (lang, text) in expected {
        let env = RealEnv::new(lang, scripted(Vec::new()));
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        let cores: Vec<String> = rows.iter().map(|(core, _)| co(*core)).collect();
        let knobs: Vec<&str> = cores.iter().map(String::as_str).collect();
        let kept: Vec<(&str, i32)> = knobs.iter().map(|knob| (*knob, -5)).collect();
        keep_real_step(&hwd, &kept).await;
        for of_now in [false, true] {
            for (core, rows) in &rows {
                for (loads, _) in rows.iter().filter(|(_, now)| *now == of_now) {
                    let row = passed_row(&co(*core), -5, loads.clone());
                    env.store().record_trial(&row).unwrap();
                }
            }
            if !of_now {
                rusqlite::Connection::open(&env.db)
                    .unwrap()
                    .execute_batch("UPDATE trials SET workload_version = 1;")
                    .unwrap();
            }
        }
        let scene = Scene::on(env, hwd, TestMode::IdleOnly, &knobs).await;
        assert_eq!(told(&scene).await.0.as_deref(), Some(text));
    }
}

#[tokio::test]
async fn the_model_is_told_which_loads_a_value_passed_and_where_that_is_unknown() {
    let scene = four_kept(EN).await;
    let limit = passed_row(REAL_PPT, 900, None);
    scene.env.store().record_trial(&limit).unwrap();
    let mut failed = passed_row(&co(5), -10, None);
    failed.outcome = TrialOutcome::Mce;
    scene.env.store().record_trial(&failed).unwrap();
    let (_, context) = told(&scene).await;
    let loads_of = |knob: &str| {
        let mut rows = context.history.iter();
        let row = rows
            .find(|t| t.knob == id(knob))
            .expect("it is in the history");
        row.loads.clone()
    };
    let known = finished(&[(LIGHT, None, 3), (CHANGES, Some(2000), 2), (ALL, None, 5)]);
    assert_eq!(loads_of(&co(1)), known);
    let unknown = Some(PassedLoads::NotOnRecord(NotOnRecord::Unknown));
    assert_eq!(loads_of(&co(3)), unknown);
    // A limit is told by what it cost, and a failure by its outcome.
    assert_eq!(loads_of(REAL_PPT), None);
    assert_eq!(loads_of(&co(5)), None);
    let sent = serde_json::to_value(&context.history).unwrap().to_string();
    assert!(sent.contains(r#""loads":"unknown""#), "{sent}");
    let light = r#"{"kind":"cpu_single_core_light","minutes":3}"#;
    assert!(sent.contains(light), "{sent}");
}
