//! The local test bench against an in-process daemon and the real load
//! generator.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aituner_brain::{
    BenchError, BenchRun, CancelToken, IdleGate, Interrupt, LocalBench, TestBench, watch_revert,
};
use aituner_platform::NoKernelLog;
use aituner_schema::{Goal, KnobChange, PatternKind, RevertReason};

use crate::child::own_child;
use crate::{Daemon, NoLock, User};

async fn bench(dir: &std::path::Path) -> (Daemon, LocalBench) {
    let hwd = Daemon::start(dir);
    let bench = LocalBench::new(hwd.client(), Arc::new(NoKernelLog), own_child());
    (hwd, bench)
}

fn light(duration: Duration) -> BenchRun {
    BenchRun {
        phase_id: "p1".into(),
        kind: PatternKind::CpuSingleCoreLight,
        cpu: Some(0),
        period_ms: None,
        duration,
        sampling: Duration::from_millis(500),
        metrics: Vec::new(),
        load: true,
    }
}

#[tokio::test]
async fn local_bench_runs_light_and_samples() {
    let dir = tempfile::tempdir().unwrap();
    let (_hwd, mut bench) = bench(dir.path()).await;

    let seen = bench
        .run(&light(Duration::from_secs(2)), CancelToken::new())
        .await
        .unwrap();

    assert!(
        seen.window
            .metrics
            .iter()
            .any(|m| m.metric.as_str() == "cpu.temp_c"),
        "{:?}",
        seen.window.metrics
    );
    assert_eq!(seen.mismatches, 0);
    assert!(seen.mismatch_cpus.is_empty());
    assert!(seen.window.iterations_per_s > 0.0);
    assert_eq!(seen.interrupted, None);
    assert!(seen.kernel_errors.is_empty());
}

#[tokio::test]
async fn single_core_without_cpu_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let (_hwd, mut bench) = bench(dir.path()).await;
    for kind in [
        PatternKind::CpuSingleCoreLight,
        PatternKind::CpuSingleCoreHeavy,
        PatternKind::CpuTransitions,
    ] {
        let run = BenchRun {
            kind,
            cpu: None,
            period_ms: Some(200),
            ..light(Duration::from_secs(1))
        };
        let result = bench.run(&run, CancelToken::new()).await;
        assert!(
            matches!(result, Err(BenchError::NeedsCpu(k)) if k == kind),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn user_return_cancels_run_within_one_second() {
    let dir = tempfile::tempdir().unwrap();
    let (_hwd, mut bench) = bench(dir.path()).await;
    let user = Arc::new(User::away());
    let gate = IdleGate::new(user.clone(), Arc::new(NoLock));
    let hold = gate.hold("test").await.unwrap();
    let back = user.clone();
    let started = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        back.returns();
    });

    let seen = bench
        .run(&light(Duration::from_secs(10)), hold.cancel_token())
        .await
        .unwrap();

    let took = started.elapsed();
    assert!(took < Duration::from_millis(1300), "took {took:?}");
    assert_eq!(seen.interrupted, Some(Interrupt::UserReturned));
}

#[tokio::test]
async fn revert_watcher_cancels_run() {
    let dir = tempfile::tempdir().unwrap();
    let hwd = Daemon::start(dir.path());
    let change = KnobChange {
        knob: "cpu.co.core0".parse().unwrap(),
        value: -5,
    };
    {
        let mut core = hwd.core.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        core.apply_candidate(&[change], Instant::now()).unwrap();
    }
    let client = hwd.client();
    let mut bench = LocalBench::new(client.clone(), Arc::new(NoKernelLog), own_child());
    let run = light(Duration::from_secs(10));
    let token = CancelToken::new();
    let revert = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut core = hwd.core.lock().await;
        core.revert_to_lkg(RevertReason::Thermal).unwrap();
        Instant::now()
    };
    let watched = async {
        let (seen, ()) = tokio::join!(
            bench.run(&run, token.clone()),
            watch_revert(client.clone(), Duration::from_millis(100), token.clone()),
        );
        (seen, Instant::now())
    };

    let (reverted, (seen, ended)) = tokio::join!(revert, watched);

    assert_eq!(seen.unwrap().interrupted, Some(Interrupt::HwdReverted));
    assert!(ended - reverted < Duration::from_millis(1500));
}
