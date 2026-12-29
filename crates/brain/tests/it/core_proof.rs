//! What a curve-optimizer value has to pass on real hardware before it is
//! kept, whatever loads the plan names.

use std::collections::BTreeMap;

use aituner_ai::{ConsultReason, RejectReason, TrialOutcome};
use aituner_brain::{BenchRun, Interrupt, PendingTrial};
use aituner_schema::{PatternKind, TestMode};

use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::monitor::mce_at;
use crate::pauses::Waited;
use crate::support::{REAL_BOOST, REAL_CO_CORES, RunFault};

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
async fn trial_of(cores: &[u8], patterns: &str) -> Scene {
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
async fn judged(scene: &Scene, cores: &[u8]) {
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
