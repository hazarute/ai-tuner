//! A load that crashes while the computer goes on: that is a failure of what
//! it tested, as a wrong computation is.

use aituner_ai::{ConsultReason, Lang, TrialOutcome};
use aituner_schema::{Goal, TestMode};

use crate::core_proof::trial_of;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::monitor::mce_at;
use crate::support::{REAL_BOOST, REAL_PPT, RealBench, RunFault};

/// What became of the trial of cores 2 and 3 whose first load has `fault`:
/// the outcomes, what is kept, and why the model is asked next.
async fn trial_with(fault: RunFault) -> (Vec<Vec<TrialOutcome>>, Vec<i32>, Vec<ConsultReason>) {
    let scene = trial_of(&[2, 3], ALL_CORE).await;
    scene.bench.fault_at(0, fault);
    scene.away();
    let h = scene.spawn();
    wait_for(|| !scene.env.consults().is_empty()).await;
    h.close().await;
    let outcomes = [2, 3].map(|n| scene.outcomes(&co(n), -5));
    let kept = [scene.lkg(&co(2)).await, scene.lkg(&co(3)).await];
    let asked = scene.env.consults().swap_remove(0).reasons;
    let points = scene.env.store().failure_points().unwrap();
    for n in [2, 3] {
        assert_eq!(points[&id(&co(n))], [-5], "core {n}");
    }
    (outcomes.into(), kept.into(), asked)
}

#[tokio::test]
async fn a_core_trial_fails_with_its_load_as_with_a_wrong_result() {
    for cpu in [Some(3), None] {
        let wrong = RunFault::Mismatch {
            count: 1,
            cpus: cpu.into_iter().collect(),
        };
        let (outcomes, kept, asked) = trial_with(wrong).await;
        assert_eq!(outcomes, [[TrialOutcome::ComputeMismatch]; 2]);
        assert!(asked.contains(&ConsultReason::ErrorEvent), "{asked:?}");
        let crash = trial_with(RunFault::LoadCrash(cpu, Vec::new())).await;
        assert_eq!(crash.0, [[TrialOutcome::LoadCrashed]; 2], "{cpu:?}");
        assert_eq!((crash.1, crash.2), (kept, asked), "{cpu:?}");
    }
}

/// A limit trial over kept values of cores 0 and 4 and a raised boost, whose
/// first load crashed: what is kept of them after it, and the count of
/// failures that named nobody.
async fn limit_trial_with(fault: RunFault) -> ([i32; 3], u32) {
    let env = RealEnv::new(Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (&co(4), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (&co(4), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, fault);
    let client = std::sync::Arc::new(aituner_brain::SocketHwdClient::new(&hwd.socket));
    let mut h = env.spawn(client, bench);
    crate::executor::until(&mut h, |s| s.stage == aituner_schema::Stage::Monitoring).await;
    h.close().await;
    let limit = env.trials().into_iter();
    let limit: Vec<TrialOutcome> = limit
        .filter(|t| t.knob == id(REAL_PPT) && t.value == 1000)
        .map(|t| t.outcome)
        .collect();
    assert_eq!(limit, [TrialOutcome::LoadCrashed]);
    let kept = [
        real_lkg(&hwd, &co(0)).await,
        real_lkg(&hwd, &co(4)).await,
        real_lkg(&hwd, REAL_BOOST).await,
    ];
    (kept, env.session().limit_crash_streak)
}

#[tokio::test]
async fn a_limit_trial_whose_load_crashes_blames_the_core_it_names_or_all() {
    // Logical CPU 12 belongs to core 4.
    let named = limit_trial_with(RunFault::LoadCrash(Some(12), Vec::new())).await;
    assert_eq!(named, ([-10, -9, 5575], 0));
    // A machine check beside it names the core as ever.
    let mce = mce_at(12, crate::executor::START_MS + 1000);
    let logged = limit_trial_with(RunFault::LoadCrash(None, vec![mce])).await;
    assert_eq!(logged, ([-10, -9, 5575], 0));
    let unnamed = limit_trial_with(RunFault::LoadCrash(None, Vec::new())).await;
    assert_eq!(unnamed, ([-7, -7, 5550], 1));
}
