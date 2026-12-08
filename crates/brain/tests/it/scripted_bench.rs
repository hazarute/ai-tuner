//! The scripted bench that stands in for the real one.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aituner_brain::{BenchError, BenchRun, CancelToken, Interrupt, TestBench};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::PatternKind;

use crate::support::{ScriptedBench, clean_observation};

#[tokio::test]
async fn scripted_bench_follows_its_script() {
    let run = BenchRun {
        phase_id: "p1".into(),
        kind: PatternKind::Idle,
        cpu: None,
        period_ms: None,
        duration: Duration::from_secs(120),
        sampling: Duration::from_secs(1),
        metrics: Vec::new(),
        load: true,
    };
    let error = KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: 1,
        line: "mce".into(),
        cpu: None,
    };
    let mut bench = ScriptedBench::new(vec![Err(BenchError::NeedsPeriod)]);
    bench.push_errors_since(Ok(vec![error.clone()]));
    let hooked = Arc::new(AtomicUsize::new(0));
    let count = hooked.clone();
    bench.on_run(Box::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    let runs = bench.runs();
    let mut bench: Box<dyn TestBench> = Box::new(bench);

    let first = bench.run(&run, CancelToken::new()).await;
    assert!(matches!(first, Err(BenchError::NeedsPeriod)), "{first:?}");
    let second = bench.run(&run, CancelToken::new()).await.unwrap();
    assert_eq!(second, clean_observation(&run));
    assert_eq!(bench.errors_since(0).await.unwrap(), [error]);
    assert!(bench.errors_since(0).await.unwrap().is_empty());
    assert_eq!(hooked.load(Ordering::SeqCst), 2);
    assert_eq!(*runs.lock().unwrap(), [run.clone(), run]);
}

#[tokio::test]
async fn scripted_bench_reports_a_cancelled_run() {
    let run = BenchRun {
        phase_id: "p1".into(),
        kind: PatternKind::Idle,
        cpu: None,
        period_ms: None,
        duration: Duration::from_secs(60),
        sampling: Duration::from_secs(1),
        metrics: Vec::new(),
        load: true,
    };
    let mut bench = ScriptedBench::new(Vec::new());
    let token = CancelToken::new();
    let remote = token.clone();
    // Runs only if the bench gives other tasks a turn.
    tokio::spawn(async move { remote.cancel(Interrupt::Stopped) });

    let seen = bench.run(&run, token).await.unwrap();

    assert_eq!(seen.interrupted, Some(Interrupt::Stopped));
}
