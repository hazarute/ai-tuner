//! End-to-end tests: the real `aituner-hwd` and `aituner-hwctl` binaries,
//! run against the simulator in a temp dir.

#![cfg(feature = "sim")]

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const HWD: &str = env!("CARGO_BIN_EXE_aituner-hwd");
const HWCTL: &str = env!("CARGO_BIN_EXE_aituner-hwctl");
const C3: &str = "cpu.co.core3";
/// How long the daemon may take to open its socket.
const READY: Duration = Duration::from_secs(5);
/// How long the daemon may take to exit after a signal.
const EXIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

fn valid_config(text: &str) -> String {
    #[cfg(feature = "ryzen-unverified")]
    {
        format!("unverified_family = \"boost_up\"\n{text}")
    }
    #[cfg(not(feature = "ryzen-unverified"))]
    {
        text.to_owned()
    }
}

/// A temp dir holding the config, socket and state of one simulated system.
struct Sim {
    dir: TempDir,
}

impl Sim {
    fn new() -> Sim {
        let sim = Sim {
            dir: tempfile::tempdir().unwrap(),
        };
        let cfg = format!(
            "platform = \"none\"\nsocket_path = \"{}\"\nstate_dir = \"{}\"\n\n[hardware.sim]\n",
            sim.socket().display(),
            sim.state().display()
        );
        std::fs::write(sim.config(), valid_config(&cfg)).unwrap();
        sim
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("hwd.toml")
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("run").join("hwd.sock")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("hwd.log")
    }

    /// Starts the daemon and waits until it accepts connections.
    fn start(&self) -> Daemon {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log())
            .unwrap();
        let child = Command::new(HWD)
            .arg("--config")
            .arg(self.config())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("aituner-hwd starts");
        let mut daemon = Daemon { child };
        let deadline = Instant::now() + READY;
        // Connecting, not just seeing the file: a socket left by a killed
        // daemon exists but refuses connections.
        while UnixStream::connect(self.socket()).is_err() {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!(
                    "aituner-hwd exited early with {status}: {}",
                    self.log_text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "socket not ready within {READY:?}: {}",
                self.log_text()
            );
            sleep(POLL);
        }
        daemon
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap_or_default()
    }

    /// Runs one hwctl command; returns its exit code and stdout.
    fn hwctl(&self, args: &[&str]) -> (i32, String) {
        let out = hwctl(&self.socket(), args);
        (
            out.status.code().expect("hwctl exits normally"),
            String::from_utf8(out.stdout).unwrap(),
        )
    }

    /// Runs one hwctl command that must succeed; returns its JSON output.
    fn ok(&self, args: &[&str]) -> Value {
        let (code, out) = self.hwctl(args);
        assert_eq!(code, 0, "hwctl {args:?} printed {out}");
        serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    /// The `cpu.co.core3` entry of `hwctl knobs`.
    fn c3(&self) -> Value {
        let knobs = self.ok(&["knobs"]);
        knobs["knobs"]
            .as_array()
            .expect("knob list")
            .iter()
            .find(|k| k["spec"]["id"] == C3)
            .cloned()
            .expect("cpu.co.core3 listed")
    }
}

fn hwctl(socket: &Path, args: &[&str]) -> Output {
    Command::new(HWCTL)
        .arg("--socket")
        .arg(socket)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("aituner-hwctl runs")
}

/// A running daemon. Killed on drop, so a failing test leaves no process
/// behind.
struct Daemon {
    child: Child,
}

impl Daemon {
    fn signal(&self, sig: &str) {
        let status = Command::new("kill")
            .arg(format!("-{sig}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("kill runs");
        assert!(status.success(), "kill -{sig} failed");
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + EXIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "daemon did not exit in {EXIT:?}");
            sleep(POLL);
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn sigterm_is_clean_and_lkg_persists() {
    let sim = Sim::new();
    let mut hwd = sim.start();
    assert_eq!(sim.ok(&["goal", "cool_performance"])["type"], "done");
    assert_eq!(sim.ok(&["apply", "cpu.co.core3=-5"])["type"], "done");
    assert_eq!(sim.ok(&["promote"])["type"], "done");

    hwd.signal("TERM");
    assert_eq!(hwd.wait().code(), Some(0), "{}", sim.log_text());
    assert!(sim.state().join("clean_shutdown").exists());
    assert!(!sim.socket().exists());

    let _hwd = sim.start();
    let c3 = sim.c3();
    assert_eq!(c3["lkg"], -5, "{c3}");
    assert_eq!(c3["current"], -5, "{c3}");
}

#[test]
fn sigint_is_clean() {
    let sim = Sim::new();
    let mut hwd = sim.start();
    hwd.signal("INT");
    assert_eq!(hwd.wait().code(), Some(0), "{}", sim.log_text());
    assert!(sim.state().join("clean_shutdown").exists());
    assert!(!sim.socket().exists());
}

#[test]
fn sigkill_during_candidate_is_detected() {
    let sim = Sim::new();
    let mut hwd = sim.start();
    sim.ok(&["goal", "cool_performance"]);
    sim.ok(&["apply", "cpu.co.core3=-5"]);
    sim.ok(&["promote"]);
    sim.ok(&["apply", "cpu.co.core3=-10"]);
    hwd.signal("KILL");
    hwd.wait();
    assert!(!sim.state().join("clean_shutdown").exists());

    let _hwd = sim.start();
    let events = sim.ok(&["events", "0"]);
    let crashed = events["events"]
        .as_array()
        .expect("event list")
        .iter()
        .any(|e| e["type"] == "candidate_crashed");
    assert!(crashed, "{events}");
    assert_eq!(sim.c3()["current"], -5);
}

#[test]
fn hwctl_error_exit_code() {
    let sim = Sim::new();
    let _hwd = sim.start();
    sim.ok(&["goal", "cool_performance"]);
    let (code, out) = sim.hwctl(&["apply", "cpu.co.core3=-41"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("knob_rejected"), "{out}");
}

#[test]
fn hwctl_status_and_multiple_changes() {
    let sim = Sim::new();
    let _hwd = sim.start();
    let status = sim.ok(&["status"]);
    assert_eq!(status["type"], "status");
    assert_eq!(status["monitor_only"], false);
    sim.ok(&["goal", "cool_quiet"]);
    sim.ok(&["apply", "cpu.co.core3=-5", "cpu.co.core4=-5"]);
    assert_eq!(sim.ok(&["status"])["candidate_active"], true);
    sim.ok(&["revert"]);
    assert_eq!(sim.c3()["current"], 0);
}

#[test]
fn hwctl_bad_apply_syntax_is_usage_error_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    // No daemon listens here; a usage error must come first.
    let socket = dir.path().join("none.sock");
    for bad in ["cpu.co.core3", "cpu.co.core3=-1.5", "=5", "Not A Knob=1"] {
        let out = hwctl(&socket, &["apply", bad]);
        assert_eq!(out.status.code(), Some(2), "{bad}");
        assert!(out.stdout.is_empty(), "{bad}");
    }
    let out = hwctl(&socket, &["apply"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn hwctl_connection_error_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let out = hwctl(&dir.path().join("none.sock"), &["status"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(!out.stderr.is_empty());
}

/// Runs the daemon with `config` and expects it to fail at startup; returns
/// its stderr. A daemon that starts anyway is killed after the exit
/// deadline by the guard, so the test fails instead of hanging.
fn expect_startup_failure(config: &Path) -> String {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("stderr.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let child = Command::new(HWD)
        .arg("--config")
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .expect("aituner-hwd starts");
    let mut daemon = Daemon { child };
    let status = daemon.wait();
    let err = std::fs::read_to_string(&log_path).unwrap();
    assert!(status.code().is_some(), "exits, not killed: {err}");
    assert_ne!(status.code(), Some(0), "{err}");
    err
}

#[test]
fn missing_explicit_config_fails() {
    let dir = tempfile::tempdir().unwrap();
    let err = expect_startup_failure(&dir.path().join("missing.toml"));
    assert!(err.contains("missing.toml"), "{err}");
}

#[test]
fn invalid_config_fails() {
    let sim = Sim::new();
    let base = std::fs::read_to_string(sim.config()).unwrap();
    for (extra, word) in [
        ("thermal_poll_s = 0\n", "thermal_poll_s"),
        ("heartbeat_timout_s = 30\n", "heartbeat_timout_s"),
    ] {
        std::fs::write(sim.config(), format!("{extra}{base}")).unwrap();
        let err = expect_startup_failure(&sim.config());
        assert!(err.contains(word), "{err}");
        assert!(!sim.state().exists(), "nothing started");
    }
}

#[test]
fn second_instance_is_refused_and_leaves_the_first_alone() {
    let sim = Sim::new();
    let _hwd = sim.start();
    sim.ok(&["goal", "cool_performance"]);
    let err = expect_startup_failure(&sim.config());
    assert!(err.contains("already"), "{err}");
    // The first daemon still owns its socket.
    assert_eq!(sim.ok(&["status"])["goal"], "cool_performance");
}

#[test]
fn example_config_selects_the_simulator() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/hwd-sim.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let cfg = aituner_hwd::config::HwdConfig::parse(&valid_config(&text)).unwrap();
    assert!(matches!(
        cfg.hardware,
        aituner_hwd::config::HardwareSelect::Sim(_)
    ));
    assert_eq!(cfg.platform, aituner_hwd::config::PlatformSelect::None);
    assert!(cfg.socket_path.starts_with("/tmp/aituner-sim"));
    assert!(cfg.state_dir.starts_with("/tmp/aituner-sim"));
}

#[test]
fn auto_hardware_is_monitor_only() {
    let sim = Sim::new();
    let hardware_root = tempfile::tempdir().unwrap();
    let cfg = format!(
        "platform = \"none\"\nsocket_path = \"{}\"\nstate_dir = \"{}\"\nhardware = \"auto\"\nhardware_root = \"{}\"\n",
        sim.socket().display(),
        sim.state().display(),
        hardware_root.path().display()
    );
    std::fs::write(sim.config(), valid_config(&cfg)).unwrap();
    let mut hwd = sim.start();
    assert_eq!(sim.ok(&["status"])["monitor_only"], true);
    let (code, out) = sim.hwctl(&["apply", "cpu.co.core3=-5"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("monitor_only"), "{out}");
    hwd.signal("TERM");
    assert_eq!(hwd.wait().code(), Some(0), "{}", sim.log_text());
    assert!(!sim.socket().exists());
}
