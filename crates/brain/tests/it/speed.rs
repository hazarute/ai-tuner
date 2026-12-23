//! What a limit trial costs in speed: the measuring runs, the reference at
//! factory values and the verdict against the loss the model accepted.

use std::sync::{Arc, Mutex};

use aituner_ai::ConsultReason;
use aituner_brain::BenchRun;
use aituner_schema::PatternKind;

use crate::limit_slot::*;
use crate::support::REAL_PPT;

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
