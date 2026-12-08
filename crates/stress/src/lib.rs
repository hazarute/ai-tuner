//! OS-independent, self-verifying CPU stress workloads.
//!
//! Every iteration's full result is compared against a reference computed
//! once up front; a wrong result is recorded as a [`Mismatch`].

mod patterns;
pub mod workloads;

pub use patterns::{Mismatch, Pattern, StressError, StressReport};

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use workloads::Workloads;

const SLEEP_SLICE: Duration = Duration::from_millis(50);
/// Longest run a single call may take; longer requests are capped.
const MAX_DURATION: Duration = Duration::from_secs(86_400);
/// Most mismatch details kept per CPU (the total is still counted).
const MAX_DETAILS_PER_CPU: usize = 10;

/// Which iterations get their result corrupted (tests only ever use the
/// non-`None` variants).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    #[cfg(test)]
    At(u64),
    #[cfg(test)]
    Every,
}

impl Fault {
    fn corrupts(self, index: u64) -> bool {
        match self {
            Fault::None => {
                let _ = index;
                false
            }
            #[cfg(test)]
            Fault::At(at) => at == index,
            #[cfg(test)]
            Fault::Every => true,
        }
    }
}

/// What one worker found: the first few details and the true total.
#[derive(Default)]
struct Findings {
    kept: Vec<Mismatch>,
    count: u64,
}

#[derive(Clone, Copy)]
enum Load {
    Light,
    Heavy,
}

impl Load {
    fn name(self) -> &'static str {
        match self {
            Load::Light => "light",
            Load::Heavy => "heavy",
        }
    }
}

struct Ctx<'a> {
    workloads: &'a Workloads,
    cancel: &'a AtomicBool,
    deadline: Instant,
    /// Global iteration counter, shared by all workers.
    counter: &'a AtomicU64,
    fault: Fault,
    /// Set by a worker that could not be pinned; the others stop between
    /// iterations.
    halt: AtomicBool,
    /// Tests only: the worker (by position) whose pinning is made to fail.
    fail_pin_worker: Option<usize>,
}

impl Ctx<'_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
            || self.halt.load(Ordering::Relaxed)
            || Instant::now() >= self.deadline
    }

    fn iterate(&self, cpu: u32, load: Load, out: &mut Findings) {
        let index = self.counter.fetch_add(1, Ordering::Relaxed);
        let corrupt = self.fault.corrupts(index);
        let bad = match load {
            Load::Light => self.workloads.light_iteration(corrupt),
            Load::Heavy => self.workloads.heavy_iteration(corrupt),
        };
        if let Some(detail) = bad {
            out.count += 1;
            if out.kept.len() < MAX_DETAILS_PER_CPU {
                out.kept.push(Mismatch {
                    cpu,
                    workload: load.name().to_string(),
                    detail,
                });
            }
        }
    }

    /// Sleep until `end` (or stop) in slices of at most 50 ms.
    fn sleep_until(&self, end: Instant) {
        while !self.stopped() {
            let now = Instant::now();
            if now >= end {
                return;
            }
            std::thread::sleep((end - now).min(SLEEP_SLICE));
        }
    }
}

fn available_cpus() -> Vec<core_affinity::CoreId> {
    core_affinity::get_core_ids().unwrap_or_default()
}

fn find_cpu(cpu: u32) -> Result<core_affinity::CoreId, StressError> {
    available_cpus()
        .into_iter()
        .find(|c| c.id == cpu as usize)
        .ok_or(StressError::InvalidCpu(cpu))
}

/// A report with nothing run yet, for failures before any worker started.
fn empty_report(pattern: &Pattern) -> StressReport {
    StressReport {
        pattern: pattern.clone(),
        ran_ms: 0,
        iterations: 0,
        mismatch_count: 0,
        mismatches: Vec::new(),
    }
}

fn resolve_cpus(pattern: &Pattern) -> Result<Vec<core_affinity::CoreId>, StressError> {
    match pattern {
        Pattern::SingleCoreLight { cpu }
        | Pattern::SingleCoreHeavy { cpu }
        | Pattern::Transitions { cpu, .. } => Ok(vec![find_cpu(*cpu)?]),
        Pattern::AllCoreHeavy { cpus } if cpus.is_empty() => {
            let all = available_cpus();
            if all.is_empty() {
                Err(StressError::Affinity {
                    message: "no cpus available".to_string(),
                    partial: Box::new(empty_report(pattern)),
                })
            } else {
                Ok(all)
            }
        }
        Pattern::AllCoreHeavy { cpus } => cpus.iter().map(|&c| find_cpu(c)).collect(),
        Pattern::Idle => Ok(Vec::new()),
    }
}

/// Pins the current thread. Under test the hook can make worker
/// `fail_pin_worker` fail, after a short pause so the others have started.
fn pin(ctx: &Ctx<'_>, index: usize, core: core_affinity::CoreId) -> bool {
    if ctx.fail_pin_worker == Some(index) {
        std::thread::sleep(Duration::from_millis(50));
        return false;
    }
    core_affinity::set_for_current(core)
}

/// `Err` carries only the message of a pinning failure.
fn worker(
    ctx: &Ctx<'_>,
    index: usize,
    core: core_affinity::CoreId,
    pattern: &Pattern,
) -> Result<Findings, String> {
    if !pin(ctx, index, core) {
        ctx.halt.store(true, Ordering::Relaxed);
        return Err(format!("could not pin thread to cpu {}", core.id));
    }
    let cpu = core.id as u32;
    let mut out = Findings::default();
    match pattern {
        Pattern::SingleCoreLight { .. } => {
            while !ctx.stopped() {
                ctx.iterate(cpu, Load::Light, &mut out);
            }
        }
        Pattern::SingleCoreHeavy { .. } | Pattern::AllCoreHeavy { .. } => {
            while !ctx.stopped() {
                ctx.iterate(cpu, Load::Heavy, &mut out);
            }
        }
        Pattern::Transitions { period_ms, .. } => {
            let period = Duration::from_millis(*period_ms);
            let half = period / 2;
            while !ctx.stopped() {
                let start = Instant::now();
                let busy_end = start + half;
                loop {
                    ctx.iterate(cpu, Load::Light, &mut out);
                    if ctx.stopped() || Instant::now() >= busy_end {
                        break;
                    }
                }
                ctx.sleep_until(start + period);
            }
        }
        Pattern::Idle => {}
    }
    Ok(out)
}

fn run_inner(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
    fault: Fault,
    fail_pin_worker: Option<usize>,
) -> Result<StressReport, StressError> {
    if duration.is_zero() {
        return Err(StressError::ZeroDuration);
    }
    if matches!(pattern, Pattern::Transitions { period_ms: 0, .. }) {
        return Err(StressError::ZeroPeriod);
    }
    let cores = resolve_cpus(pattern)?;

    let workloads = Workloads::new();
    let counter = AtomicU64::new(0);
    let start = Instant::now();
    let deadline = start
        .checked_add(duration.min(MAX_DURATION))
        .unwrap_or(start);
    let ctx = Ctx {
        workloads: &workloads,
        cancel,
        deadline,
        counter: &counter,
        fault,
        halt: AtomicBool::new(false),
        fail_pin_worker,
    };

    let mut mismatches = Vec::new();
    let mut mismatch_count = 0u64;
    let mut pin_failure: Option<String> = None;
    if matches!(pattern, Pattern::Idle) {
        ctx.sleep_until(ctx.deadline);
    } else {
        let results: Vec<Result<Findings, String>> = std::thread::scope(|s| {
            let handles: Vec<_> = cores
                .iter()
                .enumerate()
                .map(|(index, &core)| {
                    let ctx = &ctx;
                    s.spawn(move || worker(ctx, index, core, pattern))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("stress worker panicked"))
                .collect()
        });
        for r in results {
            match r {
                Ok(found) => {
                    mismatch_count += found.count;
                    mismatches.extend(found.kept);
                }
                Err(message) => {
                    pin_failure.get_or_insert(message);
                }
            }
        }
    }

    let report = StressReport {
        pattern: pattern.clone(),
        ran_ms: start.elapsed().as_millis() as u64,
        iterations: counter.load(Ordering::Relaxed),
        mismatch_count,
        mismatches,
    };
    match pin_failure {
        Some(message) => Err(StressError::Affinity {
            message,
            partial: Box::new(report),
        }),
        None => Ok(report),
    }
}

/// Run `pattern` for `duration` (or until `cancel` is set), verifying every iteration.
pub fn run(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
) -> Result<StressReport, StressError> {
    run_inner(pattern, duration, cancel, Fault::None, None)
}

/// Like [`run`], but corrupts the computed result of exactly iteration
/// `fault_at_iteration` (0-based, counted across all workers).
#[cfg(test)]
pub(crate) fn run_with_fault(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
    fault_at_iteration: u64,
) -> Result<StressReport, StressError> {
    run_inner(
        pattern,
        duration,
        cancel,
        Fault::At(fault_at_iteration),
        None,
    )
}

/// Like [`run_with_fault`], but corrupts every iteration.
#[cfg(test)]
pub(crate) fn run_with_fault_every_iteration(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
) -> Result<StressReport, StressError> {
    run_inner(pattern, duration, cancel, Fault::Every, None)
}

/// Like [`run_with_fault_every_iteration`], but pinning worker
/// `fail_pin_worker` fails.
#[cfg(test)]
pub(crate) fn run_with_pin_failure(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
    fail_pin_worker: usize,
) -> Result<StressReport, StressError> {
    run_inner(
        pattern,
        duration,
        cancel,
        Fault::Every,
        Some(fail_pin_worker),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workloads::{fnv1a64, heavy_reference, light_input};

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn fnv_standard_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"a"), 0xaf63dc4c8601ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x85944171f73967e8);
    }

    #[test]
    fn light_reference_value_matches_constant() {
        assert_eq!(fnv1a64(&light_input()), 0x4c568eccaeaf6c44);
    }

    #[test]
    fn heavy_reference_matches_known_values() {
        let c = heavy_reference();
        assert_eq!(c.iter().sum::<i64>(), 73);
        assert_eq!(c[0], 112);
        assert_eq!(c[127 * 128 + 127], 64);
    }

    #[test]
    fn single_core_light_runs_and_counts_iterations() {
        let cancel = AtomicBool::new(false);
        let r = run(&Pattern::SingleCoreLight { cpu: 0 }, MS(300), &cancel).unwrap();
        assert!(r.iterations > 0);
        assert!(r.mismatches.is_empty());
    }

    #[test]
    fn heavy_and_all_core_run_clean() {
        let cancel = AtomicBool::new(false);
        let r = run(&Pattern::SingleCoreHeavy { cpu: 0 }, MS(100), &cancel).unwrap();
        assert!(r.iterations > 0 && r.mismatches.is_empty());
        let r = run(&Pattern::AllCoreHeavy { cpus: vec![] }, MS(100), &cancel).unwrap();
        assert!(r.iterations > 0 && r.mismatches.is_empty());
    }

    #[test]
    fn injected_fault_is_reported() {
        let cancel = AtomicBool::new(false);
        let r = run_with_fault(&Pattern::SingleCoreLight { cpu: 0 }, MS(200), &cancel, 3).unwrap();
        assert_eq!(r.mismatch_count, 1);
        assert_eq!(r.mismatches.len(), 1);
        assert_eq!(r.mismatches[0].workload, "light");
        assert_eq!(r.mismatches[0].cpu, 0);
        let r = run_with_fault(&Pattern::SingleCoreHeavy { cpu: 0 }, MS(200), &cancel, 2).unwrap();
        assert_eq!(r.mismatches.len(), 1);
        assert_eq!(r.mismatch_count, 1);
        assert_eq!(r.mismatches[0].workload, "heavy");
    }

    #[test]
    fn mismatch_details_are_bounded_but_count_is_true() {
        let cancel = AtomicBool::new(false);
        let r =
            run_with_fault_every_iteration(&Pattern::SingleCoreLight { cpu: 0 }, MS(300), &cancel)
                .unwrap();
        assert!(r.mismatch_count > 10, "count {}", r.mismatch_count);
        assert!(r.mismatches.len() <= 10);
        assert_eq!(r.mismatch_count, r.iterations);
    }

    #[test]
    fn pin_failure_stops_other_workers_and_keeps_partial() {
        if available_cpus().len() < 2 {
            eprintln!("skipped: needs at least 2 cpus");
            return;
        }
        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        let err = run_with_pin_failure(
            &Pattern::AllCoreHeavy { cpus: vec![0, 1] },
            Duration::from_secs(10),
            &cancel,
            0,
        )
        .expect_err("pinning worker 0 fails");
        assert!(t.elapsed() < MS(500), "took {:?}", t.elapsed());
        let StressError::Affinity { message, partial } = err else {
            panic!("expected Affinity, got {err:?}");
        };
        assert!(message.contains("cpu 0"), "{message}");
        assert!(partial.mismatch_count > 0, "{partial:?}");
        assert!(!partial.mismatches.is_empty());
        assert!(partial.iterations > 0);
        assert!(!cancel.load(Ordering::Relaxed), "caller's flag untouched");
    }

    #[test]
    fn huge_duration_does_not_panic() {
        let cancel = AtomicBool::new(true);
        let r = run(&Pattern::Idle, Duration::MAX, &cancel).unwrap();
        assert_eq!(r.iterations, 0);
    }

    #[test]
    fn cancel_stops_within_deadline() {
        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(MS(100));
                cancel.store(true, Ordering::Relaxed);
            });
            run(
                &Pattern::SingleCoreHeavy { cpu: 0 },
                Duration::from_secs(10),
                &cancel,
            )
            .unwrap();
        });
        assert!(t.elapsed() < MS(300), "took {:?}", t.elapsed());
    }

    #[test]
    fn transitions_cancel_within_deadline() {
        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(MS(100));
                cancel.store(true, Ordering::Relaxed);
            });
            run(
                &Pattern::Transitions {
                    cpu: 0,
                    period_ms: 2000,
                },
                Duration::from_secs(10),
                &cancel,
            )
            .unwrap();
        });
        assert!(t.elapsed() < MS(300), "took {:?}", t.elapsed());
    }

    #[test]
    fn idle_has_no_iterations_and_cancels() {
        let cancel = AtomicBool::new(false);
        let r = run(&Pattern::Idle, MS(120), &cancel).unwrap();
        assert_eq!(r.iterations, 0);
        cancel.store(true, Ordering::Relaxed);
        let t = Instant::now();
        run(&Pattern::Idle, Duration::from_secs(10), &cancel).unwrap();
        assert!(t.elapsed() < MS(200));
    }

    #[test]
    fn invalid_cpu_is_error() {
        let cancel = AtomicBool::new(false);
        let bad = u32::MAX;
        assert_eq!(
            run(&Pattern::SingleCoreLight { cpu: bad }, MS(50), &cancel),
            Err(StressError::InvalidCpu(bad))
        );
        assert_eq!(
            run(
                &Pattern::AllCoreHeavy { cpus: vec![0, bad] },
                MS(50),
                &cancel
            ),
            Err(StressError::InvalidCpu(bad))
        );
    }

    #[test]
    fn zero_duration_and_zero_period_are_errors() {
        let cancel = AtomicBool::new(false);
        assert_eq!(
            run(&Pattern::Idle, Duration::ZERO, &cancel),
            Err(StressError::ZeroDuration)
        );
        assert_eq!(
            run(
                &Pattern::Transitions {
                    cpu: 0,
                    period_ms: 0
                },
                MS(50),
                &cancel
            ),
            Err(StressError::ZeroPeriod)
        );
    }

    #[test]
    fn report_json_round_trip() {
        let report = StressReport {
            pattern: Pattern::Transitions {
                cpu: 2,
                period_ms: 100,
            },
            ran_ms: 5,
            iterations: 7,
            mismatch_count: 1,
            mismatches: vec![Mismatch {
                cpu: 2,
                workload: "light".into(),
                detail: "x".into(),
            }],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains(r#""kind":"transitions""#));
        assert_eq!(serde_json::from_str::<StressReport>(&json).unwrap(), report);
    }
}
