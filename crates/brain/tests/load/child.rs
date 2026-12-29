//! The program as the child that runs a load of its own: it ends with the one
//! that started it, tells how the load ended, and opens nothing.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use aituner_brain::{BenchError, BenchRun, CancelToken, LoadCrash, LocalBench, TestBench, claim};
use aituner_platform::NoKernelLog;
use aituner_schema::PatternKind;
use aituner_stress::{ChildLoad, Pattern, StressError, StressReport};

use crate::Daemon;

const BRAIN: &str = env!("CARGO_BIN_EXE_aituner-brain");
const ONE: Pattern = Pattern::SingleCoreLight { cpu: 0 };
/// What the child is called, which is not what the program is called.
const NAME: &str = "aituner-load";
/// How long a load may go on without the program.
const GONE_WITHIN: Duration = Duration::from_secs(2);

/// The brain, told to run a load.
pub(crate) fn own_child() -> ChildLoad {
    ChildLoad {
        program: BRAIN.into(),
        args: vec!["--run-load".into()],
    }
}

/// The child itself, started by hand and asked for `duration` of [`ONE`].
fn asked(duration: Duration, edit: impl FnOnce(&mut Command)) -> Child {
    let mut command = Command::new(BRAIN);
    command
        .arg("--run-load")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    edit(&mut command);
    let mut child = command.spawn().unwrap();
    let request = serde_json::json!({ "pattern": ONE, "duration": duration });
    writeln!(child.stdin.as_mut().unwrap(), "{request}").unwrap();
    child
}

/// The answer of a child whose input stays open until it ends.
fn answer(mut child: Child) -> StressReport {
    let mut told = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut told)
        .unwrap();
    let mut said = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}: {said}");
    let answer: Result<StressReport, StressError> = serde_json::from_str(&told).unwrap();
    answer.unwrap()
}

/// Waits for `found` to give something.
fn until<T>(what: &str, within: Duration, mut found: impl FnMut() -> Option<T>) -> T {
    let give_up = Instant::now() + within;
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(Instant::now() < give_up, "waited too long until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The name, state and parent of a process that is there.
fn process(pid: u32) -> Option<(String, char, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.split_once('(')?;
    let (name, rest) = rest.rsplit_once(')')?;
    let mut rest = rest.split_whitespace();
    let state = rest.next()?.chars().next()?;
    Some((name.into(), state, rest.next()?.parse().ok()?))
}

/// The process under `parent` that runs a load.
fn load_under(parent: u32) -> Option<u32> {
    let all = std::fs::read_dir("/proc").unwrap();
    let pids = all.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok());
    let mut its =
        pids.filter(|&pid| process(pid).is_some_and(|(name, _, of)| of == parent && name == NAME));
    its.next()
}

/// Whether that process is there and more than a mark of its end.
fn lives(pid: u32) -> bool {
    process(pid).is_some_and(|(name, state, _)| name == NAME && state != 'Z')
}

fn send(signal: &str, pid: u32) {
    let pid = pid.to_string();
    let sent = Command::new("kill").args(["-s", signal, &pid]).status();
    assert!(sent.unwrap().success());
}

#[test]
fn the_child_runs_the_load_and_tells_what_it_did() {
    let second = Duration::from_secs(1);
    let ran = own_child()
        .run(&ONE, second, &AtomicBool::new(false))
        .unwrap();
    assert_eq!((ran.pattern, ran.mismatch_count), (ONE, 0));
    assert!(ran.iterations > 0);
    assert!(ran.ran_ms >= 1000, "{}", ran.ran_ms);
}

#[test]
fn it_opens_neither_the_configuration_nor_the_data_nor_a_socket() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("aituner");
    std::fs::create_dir(&config).unwrap();
    // The program refuses to start with that.
    std::fs::write(config.join("brain.toml"), "not a configuration").unwrap();
    let at_home = |command: &mut Command| {
        for name in ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
            command.env(name, home.path());
        }
        command.env("XDG_RUNTIME_DIR", home.path());
    };
    let mut program = Command::new(BRAIN);
    at_home(&mut program);
    let refused = program.output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");

    let ran = answer(asked(Duration::from_millis(200), at_home));
    assert!(ran.iterations > 0);
    let left = |dir: &Path| {
        let names = std::fs::read_dir(dir).unwrap();
        names
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<OsString>>()
    };
    assert_eq!(left(home.path()), ["aituner"]);
    assert_eq!(left(&config), ["brain.toml"]);
}

#[test]
fn what_starts_it_is_not_offered_to_the_user() {
    let help = Command::new(BRAIN).arg("--help").output().unwrap();
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("--config"), "{help}");
    assert!(!help.contains("run-load"), "{help}");
}

#[test]
fn it_ends_when_its_input_is_closed() {
    let mut child = asked(Duration::from_secs(60), |_| ());
    until("the load runs", Duration::from_secs(10), || {
        lives(child.id()).then_some(())
    });
    std::thread::sleep(Duration::from_millis(300));
    let told = Instant::now();
    drop(child.stdin.take());
    let ran = answer(child);
    assert!(told.elapsed() < GONE_WITHIN, "{:?}", told.elapsed());
    // Cancelled: what it did until then is told.
    assert!(ran.iterations > 0 && ran.ran_ms < 30_000, "{ran:?}");
}

/// Who stops the service tells every process of it at once. The program is
/// the one that ends the load then, and hears what it found.
#[test]
fn an_orderly_stop_is_left_to_the_program() {
    let child = asked(Duration::from_secs(2), |_| ());
    until("the load runs", Duration::from_secs(10), || {
        lives(child.id()).then_some(())
    });
    for signal in ["TERM", "INT"] {
        send(signal, child.id());
    }
    let ran = answer(child);
    assert!(ran.ran_ms >= 2000, "{ran:?}");
}

const ROLE: &str = "AITUNER_TEST_CLAIMS_AND_LOADS";

/// Not a test of its own: the program that the next one kills.
#[test]
fn plays_a_program_with_a_load() {
    let Some(dir) = std::env::var_os(ROLE) else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime = runtime.enter();
    let _claimed = claim_in(Path::new(&dir)).unwrap();
    let minute = Duration::from_secs(60);
    let ended = own_child().run(&ONE, minute, &AtomicBool::new(false));
    panic!("the load ended first: {ended:?}");
}

fn claim_in(dir: &Path) -> Result<aituner_brain::Claim, String> {
    let (data, socket) = (dir.join("data"), dir.join("brain.sock"));
    claim(&data, &socket, &dir.join("hwd.sock"), None)
}

#[test]
fn a_killed_program_leaves_no_load_and_can_be_started_again_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut program = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child::plays_a_program_with_a_load"])
        .env(ROLE, dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let load = until("the load runs", Duration::from_secs(20), || {
        load_under(program.id())
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(lives(load));

    program.kill().unwrap();
    let killed = Instant::now();
    program.wait().unwrap();
    // The next one does not have to wait for the load to end, and one of its
    // own is not taken for the old one.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime = runtime.enter();
    let _claimed = claim_in(dir.path()).unwrap();
    let ran = own_child().run(&ONE, Duration::from_millis(500), &AtomicBool::new(false));
    assert!(ran.unwrap().iterations > 0);
    let left = GONE_WITHIN.saturating_sub(killed.elapsed());
    until("the old load is gone", left, || {
        (!lives(load)).then_some(())
    });
}

fn bench_of(dir: &Path, child: ChildLoad) -> (Daemon, LocalBench) {
    let hwd = Daemon::start(dir);
    let bench = LocalBench::new(hwd.client(), Arc::new(NoKernelLog), child);
    (hwd, bench)
}

fn a_run(kind: PatternKind, cpu: Option<u32>) -> BenchRun {
    BenchRun {
        phase_id: "p1".into(),
        kind,
        cpu,
        period_ms: None,
        duration: Duration::from_secs(1),
        sampling: Duration::from_millis(100),
        metrics: Vec::new(),
        load: true,
    }
}

/// A child that does `script` once it was asked for a load.
fn shell(script: &str) -> ChildLoad {
    ChildLoad {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("read ask; {script}").into()],
    }
}

#[tokio::test]
async fn a_child_that_dies_of_the_cpu_is_a_crash_of_the_load() {
    let single = a_run(PatternKind::CpuSingleCoreLight, Some(3));
    let all = a_run(PatternKind::CpuAllCoreHeavy, None);
    for (run, cpu) in [(single, Some(3)), (all, None)] {
        for signal in ["ILL", "ABRT", "BUS", "FPE", "SEGV"] {
            let dir = tempfile::tempdir().unwrap();
            let child = shell(&format!("kill -{signal} $$"));
            let (_hwd, mut bench) = bench_of(dir.path(), child);
            let seen = bench.run(&run, CancelToken::new()).await.unwrap();
            assert_eq!(seen.load_crash, Some(LoadCrash { cpu }), "{signal}");
            assert!(seen.window.load_crashed, "{signal}");
        }
    }
}

#[tokio::test]
async fn a_child_that_ends_otherwise_says_nothing_of_the_values() {
    for script in ["kill -KILL $$", "kill -TERM $$", "exit 0", "exit 3"] {
        let dir = tempfile::tempdir().unwrap();
        let (_hwd, mut bench) = bench_of(dir.path(), shell(script));
        let run = a_run(PatternKind::CpuAllCoreHeavy, None);
        let ended = bench.run(&run, CancelToken::new()).await;
        assert!(
            matches!(ended, Err(BenchError::Stress(StressError::Child(_)))),
            "{script}: {ended:?}"
        );
    }
}
