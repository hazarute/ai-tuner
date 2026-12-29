//! A load in a process of its own, so that a crash of it is seen and does not
//! take the program with it.
//!
//! The program starts a child that runs [`child_main`], and tells it the load
//! as one JSON line on its input. The child tells how the load ended as one
//! JSON line on its output, and where a deadly signal ends it, on which CPU
//! that came. It stops when its input is closed, which is how it is cancelled
//! and also what happens when the program is gone, however that ended.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{
    MAX_DURATION, Pattern, StressError, StressReport, dying, empty_report, panic_text, run,
};

/// How a load ended, as the child tells it.
type Answer = Result<StressReport, StressError>;

/// A line on the output of the child.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Told {
    /// This and the next are an [`Answer`].
    Ok(StressReport),
    Err(StressError),
    /// The process dies of `signal`, which came on `cpu`. None where it was
    /// sent from outside.
    Died {
        signal: u32,
        cpu: Option<u32>,
    },
}

/// All that a child told.
#[derive(Debug, Default)]
struct Heard {
    answer: Option<Answer>,
    /// The signal it died of and the CPU that came on, of the first one.
    died: Option<(u32, Option<u32>)>,
}

impl Heard {
    /// Lines that are none of a child, or are cut off, tell nothing.
    fn of(output: &[u8]) -> Self {
        let mut heard = Self::default();
        for line in output.split(|&byte| byte == b'\n') {
            match serde_json::from_slice(line) {
                Ok(Told::Ok(report)) => heard.answer = Some(Ok(report)),
                Ok(Told::Err(e)) => heard.answer = Some(Err(e)),
                Ok(Told::Died { signal, cpu }) => {
                    heard.died.get_or_insert((signal, cpu));
                }
                Err(_) => {}
            }
        }
        heard
    }
}

/// Exit code of a child that was not told what to do.
const USAGE: u8 = 2;

/// How long a load may take to stop once the input of the child is closed.
/// After it the child ends all the same: nobody may be there to kill it.
const CHILD_STOPS_WITHIN: Duration = Duration::from_secs(1);

#[derive(Debug, Serialize, Deserialize)]
struct Request {
    pattern: Pattern,
    duration: Duration,
}

/// What a child does: it reads which load to run, runs it and tells how it
/// ended. The exit code is 0 once that is told, 2 where no load was asked for
/// and 1 where it cannot be told.
pub fn child_main() -> ExitCode {
    ExitCode::from(be_child(run))
}

/// [`child_main`] for any load.
fn be_child(load: impl FnOnce(&Pattern, Duration, &AtomicBool) -> Answer) -> u8 {
    if let Err(e) = dying::tell_deaths() {
        eprintln!("cannot tell of a deadly signal: {e}");
    }
    let input = std::io::stdin();
    let give_up = || std::process::exit(1);
    serve(input, &mut std::io::stdout(), load, give_up)
}

/// [`child_main`] for any input, output and load. `give_up` is called where
/// the load goes on although it was told to stop.
fn serve(
    input: impl Read + Send + 'static,
    output: &mut impl Write,
    load: impl FnOnce(&Pattern, Duration, &AtomicBool) -> Answer,
    give_up: impl FnOnce() + Send + 'static,
) -> u8 {
    let mut input = BufReader::new(input);
    let mut line = String::new();
    let request: Request = match input.read_line(&mut line).map(|_| line.trim()) {
        Ok("") => {
            eprintln!("no load was asked for");
            return USAGE;
        }
        Ok(line) => match serde_json::from_str(line) {
            Ok(request) => request,
            Err(e) => {
                eprintln!("cannot tell which load is asked for: {e}");
                return USAGE;
            }
        },
        Err(e) => {
            eprintln!("cannot read which load is asked for: {e}");
            return USAGE;
        }
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let over = Arc::new(AtomicBool::new(false));
    let watch = {
        let (cancel, over) = (cancel.clone(), over.clone());
        std::thread::Builder::new().spawn(move || {
            // Until it is closed, or cannot be read, which is as good.
            let _ = std::io::copy(&mut input, &mut std::io::sink());
            cancel.store(true, Ordering::SeqCst);
            std::thread::sleep(CHILD_STOPS_WITHIN);
            if !over.load(Ordering::SeqCst) {
                give_up();
            }
        })
    };
    // A load that nothing could stop is not begun.
    let answer = match watch {
        Err(e) => Err(StressError::Child(format!("cannot watch its input: {e}"))),
        Ok(_) => {
            let run = || load(&request.pattern, request.duration, &cancel);
            // It did not run on the CPU of the load, so that is not named.
            catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| {
                Err(StressError::Crashed {
                    cpu: None,
                    how: format!("a panic: {}", panic_text(panic.as_ref())),
                    partial: Box::new(empty_report(&request.pattern)),
                })
            })
        }
    };
    let told = serde_json::to_string(&answer)
        .map_err(std::io::Error::from)
        .and_then(|answer| writeln!(output, "{answer}"))
        .and_then(|()| output.flush());
    over.store(true, Ordering::SeqCst);
    match told {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cannot tell how the load ended: {e}");
            1
        }
    }
}

/// How often the child and the cancel flag are looked at.
const POLL: Duration = Duration::from_millis(10);

/// Most that is kept of what a child writes. The rest is read all the same,
/// so that no full pipe holds it up.
const MAX_ANSWER: usize = 4 << 20;
const MAX_COMPLAINT: usize = 300;

/// How long is waited for a child that does not end by itself.
#[derive(Clone, Copy)]
struct Patience {
    /// Beyond the time of the load, before it is told to stop.
    overrun: Duration,
    /// Once it was told to stop, before it is killed.
    stop: Duration,
}

const PATIENCE: Patience = Patience {
    overrun: Duration::from_secs(30),
    stop: Duration::from_secs(2),
};

/// The program that runs a load as a child: with `args` it has to do nothing
/// but [`child_main`].
#[derive(Debug, Clone)]
pub struct ChildLoad {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

/// A child that is killed, if it still runs, and reaped when this is dropped.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        // Neither does anything to a child that was waited for.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl ChildLoad {
    /// Like [`crate::run`], in a child. It is gone when this returns.
    ///
    /// A child that dies of a signal which a CPU raises has
    /// [`crashed`](StressError::Crashed), also after it was cancelled. Any
    /// other end without an answer is [`StressError::Child`].
    pub fn run(
        &self,
        pattern: &Pattern,
        duration: Duration,
        cancel: &AtomicBool,
    ) -> Result<StressReport, StressError> {
        self.run_within(PATIENCE, pattern, duration, cancel)
    }

    fn run_within(
        &self,
        patience: Patience,
        pattern: &Pattern,
        duration: Duration,
        cancel: &AtomicBool,
    ) -> Answer {
        let failed = |what: &str, e: std::io::Error| StressError::Child(format!("{what}: {e}"));
        let request = serde_json::to_string(&Request {
            pattern: pattern.clone(),
            duration,
        });
        let request = request.map_err(|e| failed("cannot ask for a load", e.into()))?;
        let began = Instant::now();
        let child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed("cannot be started", e))?;
        let mut child = Reaped(child);
        // Taken out of the child: waiting for it would close it.
        let mut input = child.0.stdin.take();
        let answer = keep_reading(child.0.stdout.take(), MAX_ANSWER);
        let complaint = keep_reading(child.0.stderr.take(), MAX_COMPLAINT);
        let (answer, complaint) = match (answer, complaint) {
            (Ok(answer), Ok(complaint)) => (answer, complaint),
            (Err(e), _) | (_, Err(e)) => return Err(failed("cannot be listened to", e)),
        };
        if let Some(input) = &mut input {
            // A child that ended before it read this is told by its end.
            let _ = writeln!(input, "{request}");
        }

        let ends_by = began.checked_add(duration.min(MAX_DURATION) + patience.overrun);
        let mut told_to_stop: Option<Instant> = None;
        let status = loop {
            match child.0.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => return Err(failed("cannot be waited for", e)),
            }
            let now = Instant::now();
            match told_to_stop {
                None => {
                    if cancel.load(Ordering::SeqCst) || ends_by.is_some_and(|end| now >= end) {
                        drop(input.take());
                        told_to_stop = Some(now);
                    }
                }
                Some(told) if now.duration_since(told) >= patience.stop => {
                    let _ = child.0.kill();
                    break child
                        .0
                        .wait()
                        .map_err(|e| failed("cannot be waited for", e))?;
                }
                Some(_) => {}
            }
            std::thread::sleep(POLL);
        };
        let Heard { answer, died } = Heard::of(&answer.join().unwrap_or_default());
        let complaint = complaint.join().unwrap_or_default();
        let complaint = String::from_utf8_lossy(&complaint);
        let complaint = match complaint.trim() {
            "" => String::new(),
            said => format!(", and said: {said}"),
        };

        // The death first: what it told before may be all that was found. Its
        // last words count also if something else ended it while it died.
        let (said, on) = died.unzip();
        if let Some(signal) = dying::signal_of(status)
            .and_then(dying::name_of)
            .or_else(|| said.and_then(dying::name_of))
        {
            let partial = match answer {
                Some(Ok(report)) => Box::new(report),
                Some(Err(
                    StressError::Affinity { partial, .. } | StressError::Crashed { partial, .. },
                )) => partial,
                _ => Box::new(StressReport {
                    ran_ms: u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX),
                    ..empty_report(pattern)
                }),
            };
            return Err(StressError::Crashed {
                // Without its last words a load of one CPU was on that. It is
                // not where the program was loaded and the references were
                // computed, which takes some milliseconds at the beginning.
                cpu: on.flatten().or(pattern.single_cpu()),
                how: format!("its process died of {signal}{complaint}"),
                partial,
            });
        }
        answer.unwrap_or_else(|| {
            Err(StressError::Child(format!(
                "ended without a report ({status}){complaint}"
            )))
        })
    }
}

/// Reads `from` to its end on a thread of its own, and gives the first `most`
/// bytes of it.
fn keep_reading(
    from: Option<impl Read + Send + 'static>,
    most: usize,
) -> std::io::Result<JoinHandle<Vec<u8>>> {
    std::thread::Builder::new().spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut from) = from {
            // What was read before an error counts.
            let _ = from.by_ref().take(most as u64).read_to_end(&mut kept);
            let _ = std::io::copy(&mut from, &mut std::io::sink());
        }
        kept
    })
}

/// What a process can die of without a signal from outside.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Death {
    BadAddress,
    /// One that no memory can have, which the kernel tells of in another way.
    ImpossibleAddress,
    StackOverflow,
    IllegalInstruction,
    /// The program goes on behind it, if it is let: it does not come again.
    Breakpoint,
    Abort,
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl Death {
    const ALL: [(Death, &str); 6] = [
        (Death::BadAddress, "SIGSEGV"),
        (Death::ImpossibleAddress, "SIGSEGV"),
        (Death::StackOverflow, "SIGSEGV"),
        (Death::IllegalInstruction, "SIGILL"),
        (Death::Breakpoint, "SIGTRAP"),
        (Death::Abort, "SIGABRT"),
    ];

    pub(crate) fn die(self) {
        use std::arch::asm;
        use std::hint::black_box;

        fn read(address: usize) {
            // SAFETY: none. That it is no valid address is the point.
            black_box(unsafe { std::ptr::read_volatile(address as *const u8) });
        }
        #[allow(unconditional_recursion)]
        fn deeper(above: &[u8; 1024]) -> u8 {
            let more = black_box([above[0]; 1024]);
            deeper(&more).wrapping_add(more[7])
        }
        match self {
            Death::BadAddress => read(black_box(8)),
            Death::ImpossibleAddress => read(black_box(1 << 60)),
            Death::StackOverflow => {
                black_box(deeper(&[1; 1024]));
            }
            // SAFETY: both end the process, or do nothing.
            Death::IllegalInstruction => unsafe { asm!("ud2") },
            Death::Breakpoint => unsafe { asm!("int3") },
            Death::Abort => std::process::abort(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::PipeWriter;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;
    use crate::{Mismatch, run_with_fault_every_iteration};

    const MS: fn(u64) -> Duration = Duration::from_millis;
    const ONE: Pattern = Pattern::SingleCoreLight { cpu: 0 };

    fn all_cores() -> Pattern {
        Pattern::AllCoreHeavy { cpus: Vec::new() }
    }

    // The side of the child.

    fn never() {
        panic!("the load did stop");
    }

    fn asked(pattern: &Pattern, duration: Duration) -> (std::io::PipeReader, PipeWriter) {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let request = Request {
            pattern: pattern.clone(),
            duration,
        };
        let line = serde_json::to_string(&request).unwrap();
        writeln!(writer, "{line}").unwrap();
        (reader, writer)
    }

    fn answer_in(output: &[u8]) -> Answer {
        let text = std::str::from_utf8(output).unwrap();
        assert!(text.ends_with('\n') && text.lines().count() == 1, "{text}");
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn the_child_answers_as_run_does() {
        let (input, _open) = asked(&ONE, MS(200));
        let mut output = Vec::new();
        assert_eq!(serve(input, &mut output, run, never), 0);
        let report = answer_in(&output).unwrap();
        assert_eq!(report.pattern, ONE);
        assert!(report.ran_ms >= 200 && report.iterations > 0, "{report:?}");
        assert_eq!((report.mismatch_count, report.mismatches.len()), (0, 0));

        for (pattern, duration) in [
            (Pattern::SingleCoreLight { cpu: u32::MAX }, MS(200)),
            (ONE, Duration::ZERO),
        ] {
            let (input, _open) = asked(&pattern, duration);
            let mut output = Vec::new();
            assert_eq!(serve(input, &mut output, run, never), 0);
            let expected = run(&pattern, duration, &AtomicBool::new(false));
            assert!(expected.is_err());
            assert_eq!(answer_in(&output), expected);
        }
    }

    #[test]
    fn a_closed_input_stops_the_load_and_what_it_found_is_told() {
        let (input, open) = asked(&ONE, Duration::from_secs(20));
        let began = Instant::now();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(MS(200));
            drop(open);
        });
        let mut output = Vec::new();
        assert_eq!(
            serve(input, &mut output, run_with_fault_every_iteration, never),
            0
        );
        closer.join().unwrap();
        assert!(began.elapsed() < MS(1000), "took {:?}", began.elapsed());
        let report = answer_in(&output).unwrap();
        assert!(report.ran_ms >= 150, "{report:?}");
        assert!(report.mismatch_count > 0 && !report.mismatches.is_empty());
    }

    #[test]
    fn a_load_that_does_not_stop_is_given_up() {
        let (input, open) = asked(&ONE, Duration::from_secs(20));
        drop(open);
        let (tell, told) = mpsc::channel();
        let began = Instant::now();
        let hangs = move |pattern: &Pattern, _: Duration, _: &AtomicBool| {
            told.recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(crate::empty_report(pattern))
        };
        let gave_up = move || tell.send(()).unwrap();
        serve(input, &mut Vec::new(), hangs, gave_up);
        let took = began.elapsed();
        assert!(took >= MS(500) && took < MS(1800), "took {took:?}");
    }

    #[test]
    fn a_panic_outside_the_workers_is_a_crash_on_no_known_cpu() {
        let (input, _open) = asked(&ONE, MS(100));
        let mut output = Vec::new();
        let panics = |_: &Pattern, _: Duration, _: &AtomicBool| panic!("made up by the test");
        assert_eq!(serve(input, &mut output, panics, never), 0);
        let ended = answer_in(&output);
        assert!(
            matches!(&ended, Err(StressError::Crashed { cpu: None, how, .. })
                if how.contains("made up by the test")),
            "{ended:?}"
        );
    }

    #[test]
    fn a_child_without_a_request_tells_nothing() {
        for request in ["", "\n", "not a request\n", "{\"pattern\":"] {
            let mut output = Vec::new();
            let load = |_: &Pattern, _: Duration, _: &AtomicBool| panic!("nothing was asked for");
            let input = std::io::Cursor::new(request.as_bytes().to_vec());
            assert_eq!(serve(input, &mut output, load, never), USAGE, "{request:?}");
            assert!(output.is_empty(), "{request:?}");
        }
    }

    // The side of the program, with a shell in the place of the child.

    fn sh(script: &str) -> ChildLoad {
        ChildLoad {
            program: "/bin/sh".into(),
            args: ["-c", &format!("ulimit -c 0; {script}")]
                .map(OsString::from)
                .into(),
        }
    }

    fn ends(script: &str, pattern: &Pattern) -> Answer {
        sh(script).run(pattern, MS(100), &AtomicBool::new(false))
    }

    fn found_one(pattern: &Pattern) -> StressReport {
        StressReport {
            ran_ms: 70,
            iterations: 7,
            mismatch_count: 1,
            mismatches: vec![Mismatch {
                cpu: 0,
                workload: "light".into(),
                detail: "x".into(),
            }],
            ..crate::empty_report(pattern)
        }
    }

    /// The shell command that tells `answer`.
    fn tells(answer: &Answer) -> String {
        format!("echo '{}'", serde_json::to_string(answer).unwrap())
    }

    #[test]
    fn what_the_child_tells_is_what_the_run_gives() {
        let partial = Box::new(found_one(&ONE));
        for answer in [
            Ok(found_one(&ONE)),
            Err(StressError::InvalidCpu(7)),
            Err(StressError::Affinity {
                message: "cpu 0".into(),
                partial: partial.clone(),
            }),
            Err(StressError::Crashed {
                cpu: Some(3),
                how: "a worker panicked".into(),
                partial,
            }),
        ] {
            assert_eq!(ends(&tells(&answer), &ONE), answer);
        }
    }

    #[test]
    fn a_death_by_a_signal_that_a_cpu_raises_is_a_crash() {
        for signal in ["SEGV", "ILL", "FPE", "BUS", "ABRT", "TRAP", "SYS"] {
            for (pattern, on) in [(ONE, Some(0)), (all_cores(), None)] {
                let ended = ends(&format!("kill -{signal} $$"), &pattern);
                let Err(StressError::Crashed { cpu, how, partial }) = ended else {
                    panic!("{signal}: {ended:?}");
                };
                assert_eq!(cpu, on, "{signal}");
                assert!(how.contains(&format!("SIG{signal}")), "{how}");
                assert_eq!((partial.pattern, partial.mismatch_count), (pattern, 0));
            }
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const ROLE: &str = "AITUNER_TEST_DIES_OF";

    /// Not a test of its own: the child of the next one. The worker on CPU 1
    /// dies, those on the others find wrong results until then.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn plays_a_child_that_dies() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        let mut all = Death::ALL.into_iter().map(|(death, _)| death);
        let death = all.find(|death| format!("{death:?}") == role).unwrap();
        println!();
        let fault = crate::Fault::DieOn(1, death);
        std::process::exit(i32::from(be_child(|pattern, duration, cancel| {
            let kernels = crate::Kernel::available();
            crate::run_inner(pattern, duration, cancel, fault, None, &kernels)
        })));
    }

    /// How the load of all cores ends, whose worker on CPU 1 dies of `death`.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn died_of(death: Death) -> Answer {
        let program = std::env::current_exe().unwrap();
        let load = sh(&format!(
            "{ROLE}={death:?} exec '{}' --exact child::tests::plays_a_child_that_dies --nocapture",
            program.display()
        ));
        load.run(
            &all_cores(),
            Duration::from_secs(5),
            &AtomicBool::new(false),
        )
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn a_child_that_dies_names_the_cpu_it_died_on() {
        if crate::available_cpus().len() < 2 {
            eprintln!("skipped: needs at least 2 cpus");
            return;
        }
        for (death, signal) in Death::ALL {
            let ended = died_of(death);
            let Err(StressError::Crashed { cpu, how, .. }) = &ended else {
                panic!("{death:?}: {ended:?}");
            };
            assert_eq!(*cpu, Some(1), "{death:?}: {how}");
            assert!(how.contains(signal), "{death:?}: {how}");
        }
    }

    #[test]
    fn a_crash_after_the_report_keeps_what_was_found() {
        let script = format!("{}; kill -SEGV $$", tells(&Ok(found_one(&ONE))));
        let ended = ends(&script, &ONE);
        assert!(
            matches!(&ended, Err(StressError::Crashed { partial, .. }) if **partial == found_one(&ONE)),
            "{ended:?}"
        );
    }

    #[test]
    fn an_end_that_says_nothing_about_the_cpu_is_no_crash() {
        for script in [
            "kill -KILL $$",
            "kill -TERM $$",
            "kill -INT $$",
            "exit 0",
            "exit 101",
            "echo hello",
            "echo '{\"Ok\":'",
            "echo 'cannot do that' >&2; exit 2",
        ] {
            let ended = ends(script, &ONE);
            assert!(
                matches!(ended, Err(StressError::Child(_))),
                "{script}: {ended:?}"
            );
        }
        let told = ends("echo 'cannot do that' >&2; exit 2", &ONE).unwrap_err();
        assert!(told.to_string().contains("cannot do that"), "{told}");
        let missing = ChildLoad {
            program: "/no/such/program".into(),
            args: Vec::new(),
        };
        let ended = missing.run(&ONE, MS(100), &AtomicBool::new(false));
        assert!(matches!(ended, Err(StressError::Child(_))), "{ended:?}");
    }

    #[test]
    fn a_child_may_say_more_than_a_pipe_holds() {
        let noise = "head -c 1000000 /dev/zero";
        let answer = Ok(found_one(&ONE));
        let ended = ends(&format!("{noise} >&2; {}", tells(&answer)), &ONE);
        assert_eq!(ended, answer);
        let ended = ends(&format!("{noise}{noise}; {}", "0".repeat(2)), &ONE);
        assert!(matches!(ended, Err(StressError::Child(_))));
    }

    /// Runs `script`, which gets the name of a file to write its process ID
    /// to, and cancels it after a moment. Gives also how long it took from
    /// then, and whether the process is gone.
    fn cancelled(script: &str) -> (Answer, Duration, bool) {
        let at = std::env::temp_dir().join(format!(
            "aituner-child-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let load = sh(&format!("echo $$ > '{}'; {script}", at.display()));
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let later = std::thread::spawn(move || {
            std::thread::sleep(MS(300));
            flag.store(true, Ordering::SeqCst);
            Instant::now()
        });
        let ended = load.run(&ONE, Duration::from_secs(20), &cancel);
        let took = later.join().unwrap().elapsed();
        let pid = std::fs::read_to_string(&at).unwrap();
        std::fs::remove_file(&at).unwrap();
        let gone = !std::path::Path::new("/proc").join(pid.trim()).exists();
        (ended, took, gone)
    }

    /// Waits for the end of the input, as the child does.
    const UNTIL_CLOSED: &str = "cat > /dev/null";

    #[test]
    fn a_cancelled_child_still_tells_what_it_found() {
        let answer = Ok(found_one(&ONE));
        let (ended, took, gone) = cancelled(&format!("{UNTIL_CLOSED}; {}", tells(&answer)));
        assert_eq!(ended, answer);
        assert!(took < MS(200) && gone, "took {took:?}, gone {gone}");
    }

    #[test]
    fn a_crash_after_the_cancel_is_still_one() {
        let (ended, _, gone) = cancelled(&format!("{UNTIL_CLOSED}; kill -SEGV $$"));
        assert!(
            matches!(ended, Err(StressError::Crashed { cpu: Some(0), .. })),
            "{ended:?}"
        );
        assert!(gone);
    }

    /// Dying may take its time, as where the system writes down the memory.
    #[test]
    fn a_child_that_is_killed_as_it_dies_did_crash() {
        let dies = r#"echo '{"Died":{"signal":11,"cpu":5}}'; exec sleep 60"#;
        let (ended, _, gone) = cancelled(dies);
        assert!(
            matches!(&ended, Err(StressError::Crashed { cpu: Some(5), how, .. })
                if how.contains("SIGSEGV")),
            "{ended:?}"
        );
        assert!(gone);
    }

    #[test]
    fn a_child_that_does_not_stop_is_killed_which_is_no_crash() {
        let (ended, took, gone) = cancelled("exec sleep 60");
        assert!(matches!(ended, Err(StressError::Child(_))), "{ended:?}");
        assert!(took < MS(2500) && gone, "took {took:?}, gone {gone}");
    }

    #[test]
    fn a_child_that_runs_over_its_time_is_ended() {
        let short = Patience {
            overrun: MS(200),
            stop: MS(200),
        };
        let cancel = AtomicBool::new(false);
        let began = Instant::now();
        let ended = sh("exec sleep 60").run_within(short, &ONE, MS(100), &cancel);
        assert!(matches!(ended, Err(StressError::Child(_))), "{ended:?}");
        let took = began.elapsed();
        assert!(took >= MS(500) && took < MS(2000), "took {took:?}");
    }
}
