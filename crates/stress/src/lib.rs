//! OS-independent, self-verifying CPU stress workloads.
//!
//! Every iteration's full result is compared against a reference computed
//! once up front; a wrong result is recorded as a [`Mismatch`].

mod child;
#[cfg_attr(not(unix), path = "dying_elsewhere.rs")]
mod dying;
mod kernels;
mod patterns;
pub mod workloads;

pub use child::{ChildLoad, child_main};
pub use kernels::Kernel;
pub use patterns::{Mismatch, Pattern, StressError, StressReport};

use kernels::Matrix;
use std::iter;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use workloads::{Slip, Workloads};

/// Which work the iterations of the loads are. Iterations per second are
/// comparable only within one version, so whatever is stored of them is stored
/// with it, and what has none is of version 1. It goes up with every change of
/// what an iteration computes, of the kernels or of their turns.
///
/// Version 1 had one heavy load, with scalar arithmetic only.
pub const WORKLOAD_VERSION: u32 = 2;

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
    /// The worker on this CPU panics, a moment after the others began to find
    /// wrong results.
    #[cfg(test)]
    PanicOn(u32),
    /// As [`Fault::PanicOn`], but the whole process dies there.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    DieOn(u32, child::Death),
}

impl Fault {
    fn corrupts(self, cpu: u32, index: u64) -> bool {
        match self {
            Fault::None => {
                let _ = (cpu, index);
                false
            }
            #[cfg(test)]
            Fault::At(at) => at == index,
            #[cfg(test)]
            Fault::Every => true,
            #[cfg(test)]
            Fault::PanicOn(bad) if bad == cpu => {
                std::thread::sleep(Duration::from_millis(50));
                panic!("index out of bounds, as made up by the test");
            }
            #[cfg(test)]
            Fault::PanicOn(_) => true,
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            Fault::DieOn(bad, death) => {
                if bad == cpu {
                    std::thread::sleep(Duration::from_millis(50));
                    death.die();
                }
                true
            }
        }
    }
}

/// Hears of the first wrong result on each CPU as soon as it is found, from
/// the worker that found it: the end of the load may never come.
type Tell<'a> = dyn Fn(&Mismatch) + Sync + 'a;

/// What one worker found: the first few details and the true total.
#[derive(Default)]
struct Findings {
    kept: Vec<Mismatch>,
    count: u64,
}

/// What one iteration computes.
#[derive(Clone, Copy)]
enum Load {
    Light,
    Heavy(Kernel),
}

impl Load {
    fn name(self) -> &'static str {
        match self {
            Load::Light => "light",
            Load::Heavy(kernel) => kernel.name(),
        }
    }
}

/// The iterations a worker of `pattern` makes, one after the other and then
/// from the beginning again.
///
/// It is a fixed round, and no matter of time or of what the other workers do:
/// the speeds of two runs are compared, so both must have the same mix of work.
fn round_of(pattern: &Pattern, kernels: &[Kernel]) -> Vec<Load> {
    let heavy = kernels.iter().copied().map(Load::Heavy);
    match pattern {
        Pattern::SingleCoreLight { .. } => vec![Load::Light],
        Pattern::SingleCoreHeavy { .. } | Pattern::AllCoreHeavy { .. } => heavy.collect(),
        Pattern::Transitions { .. } => iter::once(Load::Light).chain(heavy).collect(),
        Pattern::Idle => Vec::new(),
    }
}

struct Ctx<'a> {
    workloads: &'a Workloads,
    cancel: &'a AtomicBool,
    deadline: Instant,
    /// Global iteration counter, shared by all workers.
    counter: &'a AtomicU64,
    fault: Fault,
    tell: &'a Tell<'a>,
    /// Set where a worker could not be pinned or panicked; the others stop
    /// between iterations.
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

    /// One iteration of `load`. `buffer` is what the worker makes its products
    /// in: a new one each time would cost time that is not spent on the load.
    fn iterate(&self, cpu: u32, load: Load, buffer: &mut Matrix, out: &mut Findings) {
        let index = self.counter.fetch_add(1, Ordering::Relaxed);
        let corrupt = self.fault.corrupts(cpu, index);
        let bad = match load {
            Load::Light => self.workloads.light_iteration(corrupt),
            Load::Heavy(kernel) => {
                let slip = corrupt.then_some(Slip::Wrong { pass: 0 });
                self.workloads.heavy_turn(kernel, buffer, slip)
            }
        };
        if let Some(detail) = bad {
            out.count += 1;
            if out.kept.len() < MAX_DETAILS_PER_CPU {
                let mismatch = Mismatch {
                    cpu,
                    workload: load.name().to_string(),
                    detail,
                };
                if out.kept.is_empty() {
                    (self.tell)(&mismatch);
                }
                out.kept.push(mismatch);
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

/// Stops the other workers if this one panics: their findings are to be told
/// now, and not at the end of a run that has failed already.
struct HaltOnPanic<'a>(&'a AtomicBool);

impl Drop for HaltOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

/// What a panic said.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("no message")
}

/// `Err` carries only the message of a pinning failure.
fn worker(
    ctx: &Ctx<'_>,
    index: usize,
    core: core_affinity::CoreId,
    pattern: &Pattern,
    round: &[Load],
) -> Result<Findings, String> {
    let _halt = HaltOnPanic(&ctx.halt);
    if !pin(ctx, index, core) {
        ctx.halt.store(true, Ordering::Relaxed);
        return Err(format!("could not pin thread to cpu {}", core.id));
    }
    let cpu = core.id as u32;
    let mut out = Findings::default();
    let mut buffer = Matrix::zeroed();
    // It goes on over the rests, or a short busy time would never get to the
    // end of the round.
    let mut turns = round.iter().copied().cycle();
    let mut iterate = || {
        if let Some(load) = turns.next() {
            ctx.iterate(cpu, load, &mut buffer, &mut out);
        }
    };
    match pattern {
        Pattern::SingleCoreLight { .. }
        | Pattern::SingleCoreHeavy { .. }
        | Pattern::AllCoreHeavy { .. } => {
            while !ctx.stopped() {
                iterate();
            }
        }
        Pattern::Transitions { period_ms, .. } => {
            let period = Duration::from_millis(*period_ms);
            let half = period / 2;
            while !ctx.stopped() {
                let start = Instant::now();
                let busy_end = start + half;
                loop {
                    iterate();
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
    kernels: &[Kernel],
    tell: &Tell<'_>,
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
        tell,
        halt: AtomicBool::new(false),
        fail_pin_worker,
    };

    let round = round_of(pattern, kernels);
    let mut mismatches = Vec::new();
    let mut mismatch_count = 0u64;
    let mut pin_failure: Option<String> = None;
    let mut crash: Option<(u32, String)> = None;
    if matches!(pattern, Pattern::Idle) {
        ctx.sleep_until(ctx.deadline);
    } else {
        std::thread::scope(|s| {
            let started: Vec<_> = cores
                .iter()
                .enumerate()
                .map(|(index, &core)| {
                    let (ctx, round) = (&ctx, &round);
                    let work = move || worker(ctx, index, core, pattern, round);
                    let thread = std::thread::Builder::new().spawn_scoped(s, work);
                    if thread.is_err() {
                        ctx.halt.store(true, Ordering::Relaxed);
                    }
                    (core.id as u32, thread)
                })
                .collect();
            for (cpu, thread) in started {
                match thread.map(|thread| thread.join()) {
                    Ok(Ok(Ok(found))) => {
                        mismatch_count += found.count;
                        mismatches.extend(found.kept);
                    }
                    Ok(Ok(Err(message))) => {
                        pin_failure.get_or_insert(message);
                    }
                    Ok(Err(panic)) => {
                        crash.get_or_insert_with(|| {
                            let said = panic_text(panic.as_ref());
                            (cpu, format!("the worker on cpu {cpu} panicked: {said}"))
                        });
                    }
                    // The system is short of something: no fault of the CPU.
                    Err(e) => {
                        pin_failure
                            .get_or_insert(format!("could not start a thread for cpu {cpu}: {e}"));
                    }
                }
            }
        });
    }

    let report = StressReport {
        pattern: pattern.clone(),
        ran_ms: start.elapsed().as_millis() as u64,
        iterations: counter.load(Ordering::Relaxed),
        mismatch_count,
        mismatches,
    };
    let partial = Box::new(report);
    match (crash, pin_failure) {
        (Some((cpu, how)), _) => Err(StressError::Crashed {
            cpu: Some(cpu),
            how,
            partial,
        }),
        (None, Some(message)) => Err(StressError::Affinity { message, partial }),
        (None, None) => Ok(*partial),
    }
}

/// Run `pattern` for `duration` (or until `cancel` is set), verifying every iteration.
pub fn run(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
) -> Result<StressReport, StressError> {
    run_telling(pattern, duration, cancel, &|_| ())
}

/// Like [`run`], and tells `tell` of each CPU's first wrong result at once.
fn run_telling(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
    tell: &Tell<'_>,
) -> Result<StressReport, StressError> {
    run_inner(
        pattern,
        duration,
        cancel,
        Fault::None,
        None,
        &Kernel::available(),
        tell,
    )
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
        &Kernel::available(),
        &|_| (),
    )
}

/// Like [`run_with_fault`], but corrupts every iteration.
#[cfg(test)]
pub(crate) fn run_with_fault_every_iteration(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
) -> Result<StressReport, StressError> {
    run_with_kernels(pattern, duration, cancel, &Kernel::available())
}

/// Like [`run_with_fault_every_iteration`], on a CPU that has just `kernels`.
#[cfg(test)]
pub(crate) fn run_with_kernels(
    pattern: &Pattern,
    duration: Duration,
    cancel: &AtomicBool,
    kernels: &[Kernel],
) -> Result<StressReport, StressError> {
    run_inner(
        pattern,
        duration,
        cancel,
        Fault::Every,
        None,
        kernels,
        &|_| (),
    )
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
        &Kernel::available(),
        &|_| (),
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
        assert_eq!(c.iter().sum::<i64>(), 22_829_735_439_354_732);
        assert_eq!(c[0], 267_028_045_565_100);
        assert_eq!(c[127 * 128 + 127], 53_051_807_658_438);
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
        let third = Kernel::available().into_iter().cycle().nth(2).unwrap();
        assert_eq!(r.mismatches[0].workload, third.name());
    }

    /// The loads that the mismatches on `cpu` name, in order.
    fn loads_on(report: &StressReport, cpu: u32) -> Vec<&str> {
        let its = report.mismatches.iter().filter(|m| m.cpu == cpu);
        its.map(|m| m.workload.as_str()).collect()
    }

    /// `seen` holds more than one round of `turns`, in order from the first.
    fn assert_takes_turns(seen: &[&str], turns: &[&str]) {
        assert!(seen.len() > turns.len(), "{seen:?}");
        let expected: Vec<&str> = turns.iter().copied().cycle().take(seen.len()).collect();
        assert_eq!(seen, expected);
    }

    fn names(kernels: &[Kernel]) -> Vec<&'static str> {
        kernels.iter().map(|k| k.name()).collect()
    }

    #[test]
    fn kernels_have_names_of_their_own() {
        let all = [Kernel::Scalar, Kernel::Avx2Fma, Kernel::Avx512];
        assert_eq!(names(&all), ["heavy-scalar", "heavy-avx2", "heavy-avx512"]);
    }

    #[test]
    fn heavy_load_takes_turns_through_the_kernels() {
        let cancel = AtomicBool::new(false);
        let pattern = Pattern::SingleCoreHeavy { cpu: 0 };
        let r = run_with_fault_every_iteration(&pattern, MS(300), &cancel).unwrap();
        assert_takes_turns(&loads_on(&r, 0), &names(&Kernel::available()));
    }

    /// Every worker begins with the first kernel and goes on by its own count,
    /// however the iterations of the others fall in between.
    #[test]
    fn each_worker_counts_its_own_turns() {
        if available_cpus().len() < 2 {
            eprintln!("skipped: needs at least 2 cpus");
            return;
        }
        let cancel = AtomicBool::new(false);
        let pattern = Pattern::AllCoreHeavy { cpus: vec![0, 1] };
        let r = run_with_fault_every_iteration(&pattern, MS(300), &cancel).unwrap();
        for cpu in [0, 1] {
            assert_takes_turns(&loads_on(&r, cpu), &names(&Kernel::available()));
        }
    }

    /// The rests do not start the round anew: with a busy half that has room
    /// for one turn, the last kernel gets its turn as well.
    #[test]
    fn transitions_take_turns_over_the_rests() {
        let cancel = AtomicBool::new(false);
        let pattern = Pattern::Transitions {
            cpu: 0,
            period_ms: 1,
        };
        let r = run_with_fault_every_iteration(&pattern, MS(500), &cancel).unwrap();
        let mut turns = vec!["light"];
        turns.extend(names(&Kernel::available()));
        assert_takes_turns(&loads_on(&r, 0), &turns);
    }

    #[test]
    fn light_load_stays_light() {
        let cancel = AtomicBool::new(false);
        let pattern = Pattern::SingleCoreLight { cpu: 0 };
        let r = run_with_fault_every_iteration(&pattern, MS(200), &cancel).unwrap();
        assert_takes_turns(&loads_on(&r, 0), &["light"]);
    }

    #[test]
    fn a_cpu_without_vector_units_runs_every_pattern() {
        let cancel = AtomicBool::new(false);
        let scalar = [Kernel::Scalar];
        let run = |pattern: Pattern| {
            let clean = run_inner(
                &pattern,
                MS(200),
                &cancel,
                Fault::None,
                None,
                &scalar,
                &|_| (),
            )
            .unwrap();
            assert!(clean.mismatches.is_empty(), "{clean:?}");
            assert_eq!(clean.iterations > 0, pattern != Pattern::Idle);
            run_with_kernels(&pattern, MS(200), &cancel, &scalar).unwrap()
        };
        let r = run(Pattern::SingleCoreHeavy { cpu: 0 });
        assert_takes_turns(&loads_on(&r, 0), &["heavy-scalar"]);
        let r = run(Pattern::AllCoreHeavy { cpus: vec![0] });
        assert_takes_turns(&loads_on(&r, 0), &["heavy-scalar"]);
        let r = run(Pattern::Transitions {
            cpu: 0,
            period_ms: 20,
        });
        assert_takes_turns(&loads_on(&r, 0), &["light", "heavy-scalar"]);
        let r = run(Pattern::SingleCoreLight { cpu: 0 });
        assert_takes_turns(&loads_on(&r, 0), &["light"]);
        run(Pattern::Idle);
    }

    /// One of each CPU, from the worker that found it, and before the end.
    #[test]
    fn the_first_wrong_result_of_each_cpu_is_told_at_once() {
        if available_cpus().len() < 2 {
            eprintln!("skipped: needs at least 2 cpus");
            return;
        }
        let cancel = AtomicBool::new(false);
        let told = std::sync::Mutex::new(Vec::new());
        // Told of both, there is no reason to go on.
        let tell = |found: &Mismatch| {
            let mut told = told.lock().unwrap();
            told.push(found.clone());
            cancel.store(told.len() == 2, Ordering::SeqCst);
        };
        let pattern = Pattern::AllCoreHeavy { cpus: vec![0, 1] };
        let (long, kernels) = (Duration::from_secs(20), Kernel::available());
        let r = run_inner(&pattern, long, &cancel, Fault::Every, None, &kernels, &tell).unwrap();
        assert!(r.ran_ms < 10_000, "{}", r.ran_ms);
        let mut told = told.into_inner().unwrap();
        told.sort_by_key(|m| m.cpu);
        let first = |cpu| r.mismatches.iter().find(|m| m.cpu == cpu).unwrap().clone();
        assert_eq!(told, [first(0), first(1)]);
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
    fn a_worker_that_panics_is_a_crash_on_its_cpu_and_the_others_findings_stay() {
        if available_cpus().len() < 2 {
            eprintln!("skipped: needs at least 2 cpus");
            return;
        }
        let cancel = AtomicBool::new(false);
        let pattern = Pattern::AllCoreHeavy { cpus: vec![0, 1] };
        let long = Duration::from_secs(10);
        let kernels = Kernel::available();
        let t = Instant::now();
        let ended = run_inner(
            &pattern,
            long,
            &cancel,
            Fault::PanicOn(1),
            None,
            &kernels,
            &|_| (),
        );
        assert!(t.elapsed() < MS(1000), "took {:?}", t.elapsed());
        let Err(StressError::Crashed { cpu, how, partial }) = ended else {
            panic!("expected Crashed, got {ended:?}");
        };
        assert_eq!(cpu, Some(1));
        assert!(how.contains("index out of bounds"), "{how}");
        assert!(partial.mismatch_count > 0, "{partial:?}");
        assert!(partial.mismatches.iter().all(|m| m.cpu == 0));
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
