//! Hardware watchdog control: the `sp5100_tco` module plus systemd's
//! `RuntimeWatchdogUSec` property.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use aituner_platform::{PlatformError, WatchdogControl, WatchdogStatus};

use crate::command::CommandRunner;

const DRIVER: &str = "sp5100_tco";

/// Controls the hardware watchdog of this computer.
pub struct LinuxWatchdog<R: CommandRunner> {
    /// Root of the file tree that is read (`/` on a real system).
    pub root: PathBuf,
    /// File that remembers the on/off choice (`watchdog.json`).
    pub state_file: PathBuf,
    /// Timeout handed to systemd, in microseconds.
    pub timeout_us: u64,
    pub runner: R,
    lock: Mutex<()>,
}

impl<R: CommandRunner> LinuxWatchdog<R> {
    pub fn new(root: PathBuf, state_file: PathBuf, timeout_us: u64, runner: R) -> Self {
        Self {
            root,
            state_file,
            timeout_us,
            runner,
            lock: Mutex::new(()),
        }
    }

    /// Held for a whole public call so that operations never interleave.
    fn serialize(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn device_dir(&self) -> PathBuf {
        self.root.join("sys/class/watchdog/watchdog0")
    }

    fn available(&self) -> bool {
        if self.device_dir().exists() {
            return true;
        }
        let Ok(release) = fs::read_to_string(self.root.join("proc/sys/kernel/osrelease")) else {
            return false;
        };
        let dir = self
            .root
            .join("lib/modules")
            .join(release.trim())
            .join("kernel/drivers/watchdog");
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("sp5100_tco.ko"))
    }

    fn saved_enabled(&self) -> bool {
        fs::read_to_string(&self.state_file)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|v| v.get("enabled").and_then(serde_json::Value::as_bool))
            .unwrap_or(false)
    }

    /// Reads a one-line sysfs file. A missing file is `Ok(None)`.
    fn read_line(path: &Path) -> io::Result<Option<String>> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text.trim().to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Reads a sysfs flag file strictly: a missing file is `false`, only the
    /// two known values are accepted, anything else is an error.
    fn read_flag(path: &Path, off: &str, on: &str) -> io::Result<bool> {
        match Self::read_line(path)? {
            None => Ok(false),
            Some(v) if v == on => Ok(true),
            Some(v) if v == off => Ok(false),
            Some(v) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unrecognized content {v:?}"),
            )),
        }
    }

    fn read_running(&self) -> io::Result<bool> {
        Self::read_flag(&self.device_dir().join("state"), "inactive", "active")
    }

    fn read_nowayout(&self) -> io::Result<bool> {
        Self::read_flag(&self.device_dir().join("nowayout"), "0", "1")
    }

    /// Status without taking the lock. A file that cannot be read, or whose
    /// content is not recognised, counts as "not running" / "nowayout off";
    /// callers that need to tell the
    /// difference read the files themselves.
    fn status_unlocked(&self) -> WatchdogStatus {
        let available = self.available();
        let running_now = self.read_running().unwrap_or(false);
        let nowayout = self.read_nowayout().unwrap_or(false);
        let enabled = self.saved_enabled();
        WatchdogStatus {
            available,
            driver: available.then(|| DRIVER.to_string()),
            running_now,
            enabled,
            nowayout,
            change_needs_reboot: available && !enabled && running_now,
        }
    }

    fn run_checked(&self, program: &str, args: &[&str]) -> Result<(), PlatformError> {
        let output = self.runner.run(program, args)?;
        if output.status != 0 {
            return Err(PlatformError::Command {
                program: program.to_string(),
                message: format!("exit code {}: {}", output.status, output.stderr.trim()),
            });
        }
        Ok(())
    }

    fn set_property(&self, timeout_us: u64) -> Result<(), PlatformError> {
        let value = timeout_us.to_string();
        self.run_checked(
            "busctl",
            &[
                "set-property",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "RuntimeWatchdogUSec",
                "t",
                &value,
            ],
        )
    }

    /// Loads the module and arms systemd's watchdog.
    fn start(&self) -> Result<(), PlatformError> {
        if self.timeout_us == 0 {
            // A zero would switch the watchdog off instead of arming it.
            return Err(PlatformError::Io(
                "watchdog timeout must not be zero".to_string(),
            ));
        }
        self.run_checked("modprobe", &[DRIVER])?;
        self.set_property(self.timeout_us)
    }

    /// Writes the state file through a temporary file and a rename.
    fn write_state(&self) -> io::Result<()> {
        let mut tmp = self.state_file.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let result = fs::write(&tmp, r#"{"enabled":true}"#)
            .and_then(|()| fs::rename(&tmp, &self.state_file));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn remove_state(&self) -> io::Result<()> {
        match fs::remove_file(&self.state_file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn enable(&self) -> Result<WatchdogStatus, PlatformError> {
        let was_enabled = self.saved_enabled();
        self.start()?;
        if let Err(e) = self.write_state() {
            // The state file is written through a rename, so a failed write
            // leaves any earlier choice in place; nothing is deleted here.
            if was_enabled {
                // A watchdog that was already requested keeps running.
                return Err(PlatformError::Io(format!(
                    "cannot save watchdog state: {e}"
                )));
            }
            // The property is already set. With nowayout on (or unknown, as
            // the module was just loaded and the file should exist) a zero
            // would reboot the computer, so it stays.
            let nowayout_off = matches!(
                Self::read_line(&self.device_dir().join("nowayout")),
                Ok(Some(value)) if value == "0"
            );
            if nowayout_off && let Err(rollback) = self.set_property(0) {
                return Err(PlatformError::Io(format!(
                    "cannot save watchdog state: {e}; rolling back also failed: {rollback}"
                )));
            }
            return Err(PlatformError::Io(format!(
                "cannot save watchdog state: {e}"
            )));
        }
        Ok(self.status_unlocked())
    }

    fn disable(&self) -> Result<WatchdogStatus, PlatformError> {
        self.remove_state()
            .map_err(|e| PlatformError::Io(format!("cannot remove watchdog state: {e}")))?;
        let running = self.read_running();
        let nowayout = self.read_nowayout();
        let mut needs_reboot = false;
        match (running, nowayout) {
            (Ok(true), Ok(true)) | (Err(_), _) | (_, Err(_)) => needs_reboot = true,
            _ => {
                self.set_property(0)?;
                if !matches!(self.read_running(), Ok(false)) {
                    needs_reboot = true;
                }
            }
        }
        let mut status = self.status_unlocked();
        status.change_needs_reboot |= needs_reboot;
        Ok(status)
    }
}

impl<R: CommandRunner> WatchdogControl for LinuxWatchdog<R> {
    fn status(&self) -> Result<WatchdogStatus, PlatformError> {
        let _guard = self.serialize();
        Ok(self.status_unlocked())
    }

    fn set_enabled(&self, enabled: bool) -> Result<WatchdogStatus, PlatformError> {
        let _guard = self.serialize();
        if enabled {
            self.enable()
        } else {
            self.disable()
        }
    }

    fn apply_at_start(&self) -> Result<(), PlatformError> {
        let _guard = self.serialize();
        if self.saved_enabled() {
            self.start()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, FakeRunner};
    use std::sync::Arc;
    use tempfile::TempDir;

    const BUSCTL_PREFIX: [&str; 5] = [
        "set-property",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "RuntimeWatchdogUSec",
    ];

    fn busctl_args(value: &str) -> Vec<&str> {
        let mut args = BUSCTL_PREFIX.to_vec();
        args.push("t");
        args.push(value);
        args
    }

    fn ok() -> Result<CommandOutput, PlatformError> {
        Ok(CommandOutput {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn failed() -> Result<CommandOutput, PlatformError> {
        Ok(CommandOutput {
            status: 1,
            stdout: String::new(),
            stderr: "boom".into(),
        })
    }

    struct Fixture {
        dir: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            fs::create_dir_all(dir.path().join("state")).unwrap();
            Self { dir }
        }
        fn root(&self) -> PathBuf {
            self.dir.path().join("root")
        }
        fn device(&self) -> PathBuf {
            self.root().join("sys/class/watchdog/watchdog0")
        }
        fn state_file(&self) -> PathBuf {
            self.dir.path().join("state/watchdog.json")
        }
        fn with_device(&self, state: &str, nowayout: &str) {
            fs::create_dir_all(self.device()).unwrap();
            fs::write(self.device().join("state"), state).unwrap();
            fs::write(self.device().join("nowayout"), nowayout).unwrap();
        }
        fn with_saved(&self) {
            fs::write(self.state_file(), r#"{ "enabled": true }"#).unwrap();
        }
        fn watchdog<R: CommandRunner>(&self, runner: R) -> LinuxWatchdog<R> {
            fs::create_dir_all(self.root()).unwrap();
            LinuxWatchdog::new(self.root(), self.state_file(), 30_000_000, runner)
        }
    }

    fn modprobe_call() -> (String, Vec<String>) {
        ("modprobe".into(), vec![DRIVER.into()])
    }

    fn busctl_call(value: &str) -> (String, Vec<String>) {
        (
            "busctl".into(),
            busctl_args(value).iter().map(|s| s.to_string()).collect(),
        )
    }

    #[test]
    fn status_unavailable_without_module() {
        let fx = Fixture::new();
        let wd = fx.watchdog(FakeRunner::new());
        let status = wd.status().unwrap();
        assert!(!status.available);
        assert_eq!(status.driver, None);
        assert!(!status.running_now && !status.enabled && !status.nowayout);
        assert!(!status.change_needs_reboot);
    }

    #[test]
    fn status_available_when_module_file_exists() {
        let fx = Fixture::new();
        let root = fx.root();
        fs::create_dir_all(root.join("proc/sys/kernel")).unwrap();
        fs::write(root.join("proc/sys/kernel/osrelease"), "9.9.9-test\n").unwrap();
        let dir = root.join("lib/modules/9.9.9-test/kernel/drivers/watchdog");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("sp5100_tco.ko.zst"), "").unwrap();
        let status = fx.watchdog(FakeRunner::new()).status().unwrap();
        assert!(status.available);
        assert_eq!(status.driver.as_deref(), Some("sp5100_tco"));
    }

    #[test]
    fn status_reads_running_and_nowayout() {
        let fx = Fixture::new();
        fx.with_device("active\n", "1\n");
        let status = fx.watchdog(FakeRunner::new()).status().unwrap();
        assert!(status.available);
        assert!(status.running_now);
        assert!(status.nowayout);
        assert!(!status.enabled);
        assert!(status.change_needs_reboot);
    }

    #[test]
    fn enable_runs_exact_commands_in_order() {
        let fx = Fixture::new();
        fx.with_device("inactive\n", "0\n");
        let runner = FakeRunner::new()
            .expect("modprobe", &[DRIVER], ok())
            .expect("busctl", &busctl_args("30000000"), ok());
        let wd = fx.watchdog(runner);
        let status = wd.set_enabled(true).unwrap();
        assert_eq!(
            wd.runner.calls(),
            vec![modprobe_call(), busctl_call("30000000")]
        );
        wd.runner.assert_done();
        assert!(status.enabled);
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(fx.state_file()).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({ "enabled": true }));
        assert!(!fx.dir.path().join("state/watchdog.json.tmp").exists());
    }

    #[test]
    fn enable_rolls_back_property_when_state_write_fails() {
        let fx = Fixture::new();
        fx.with_device("inactive\n", "0\n");
        let runner = FakeRunner::new()
            .expect("modprobe", &[DRIVER], ok())
            .expect("busctl", &busctl_args("30000000"), ok())
            .expect("busctl", &busctl_args("0"), ok());
        let mut wd = fx.watchdog(runner);
        // The state directory does not exist, so the write fails.
        wd.state_file = fx.dir.path().join("missing/watchdog.json");
        let err = wd.set_enabled(true).unwrap_err();
        assert!(matches!(err, PlatformError::Io(_)));
        let calls = wd.runner.calls();
        assert_eq!(calls.last().unwrap(), &busctl_call("0"));
        assert_eq!(calls.len(), 3);
        wd.runner.assert_done();
    }

    #[test]
    fn enable_rollback_with_nowayout_sends_no_zero() {
        let fx = Fixture::new();
        fx.with_device("inactive\n", "0\n");
        let nowayout = fx.device().join("nowayout");
        let runner = FakeRunner::new()
            .expect("modprobe", &[DRIVER], ok())
            .expect_with("busctl", &busctl_args("30000000"), ok(), move || {
                fs::write(&nowayout, "1\n").unwrap();
            });
        let mut wd = fx.watchdog(runner);
        wd.state_file = fx.dir.path().join("missing/watchdog.json");
        assert!(wd.set_enabled(true).is_err());
        assert_eq!(
            wd.runner.calls(),
            vec![modprobe_call(), busctl_call("30000000")]
        );
        wd.runner.assert_done();
    }

    #[test]
    fn enable_rollback_with_unreadable_nowayout_sends_no_zero() {
        let fx = Fixture::new();
        // No device files at all: nowayout cannot be read.
        let runner = FakeRunner::new()
            .expect("modprobe", &[DRIVER], ok())
            .expect("busctl", &busctl_args("30000000"), ok());
        let mut wd = fx.watchdog(runner);
        wd.state_file = fx.dir.path().join("missing/watchdog.json");
        assert!(wd.set_enabled(true).is_err());
        assert_eq!(wd.runner.calls().len(), 2);
        wd.runner.assert_done();
    }

    #[test]
    fn failed_re_enable_keeps_saved_choice_and_running_watchdog() {
        let fx = Fixture::new();
        fx.with_device("active\n", "0\n");
        fx.with_saved();
        // A directory in the way of the temporary file makes the write fail.
        fs::create_dir(fx.dir.path().join("state/watchdog.json.tmp")).unwrap();
        let runner = FakeRunner::new()
            .expect("modprobe", &[DRIVER], ok())
            .expect("busctl", &busctl_args("30000000"), ok());
        let wd = fx.watchdog(runner);
        let err = wd.set_enabled(true).unwrap_err();
        assert!(matches!(err, PlatformError::Io(_)));
        assert_eq!(
            wd.runner.calls(),
            vec![modprobe_call(), busctl_call("30000000")]
        );
        assert!(fx.state_file().exists());
        assert!(wd.saved_enabled());
        wd.runner.assert_done();
    }

    #[test]
    fn disable_with_garbage_state_after_zero_needs_reboot() {
        let fx = Fixture::new();
        fx.with_device("active\n", "0\n");
        fx.with_saved();
        let state = fx.device().join("state");
        let runner = FakeRunner::new().expect_with("busctl", &busctl_args("0"), ok(), move || {
            fs::write(&state, "garbage\n").unwrap();
        });
        let wd = fx.watchdog(runner);
        let status = wd.set_enabled(false).unwrap();
        assert!(status.change_needs_reboot);
        wd.runner.assert_done();
    }

    #[test]
    fn zero_timeout_is_rejected_without_commands() {
        let fx = Fixture::new();
        fx.with_device("inactive\n", "0\n");
        fs::create_dir_all(fx.root()).unwrap();
        let wd = LinuxWatchdog::new(fx.root(), fx.state_file(), 0, FakeRunner::new());
        assert!(matches!(wd.set_enabled(true), Err(PlatformError::Io(_))));
        fx.with_saved();
        assert!(matches!(wd.apply_at_start(), Err(PlatformError::Io(_))));
        assert!(wd.runner.calls().is_empty());
    }

    #[test]
    fn enable_reports_modprobe_failure_without_busctl() {
        let fx = Fixture::new();
        let runner = FakeRunner::new().expect("modprobe", &[DRIVER], failed());
        let wd = fx.watchdog(runner);
        let err = wd.set_enabled(true).unwrap_err();
        assert!(matches!(err, PlatformError::Command { ref program, .. } if program == "modprobe"));
        assert_eq!(wd.runner.calls(), vec![modprobe_call()]);
        assert!(!fx.state_file().exists());
    }

    #[test]
    fn disable_without_nowayout_stops_now() {
        let fx = Fixture::new();
        fx.with_device("active\n", "0\n");
        fx.with_saved();
        let state = fx.device().join("state");
        let runner = FakeRunner::new().expect_with("busctl", &busctl_args("0"), ok(), move || {
            fs::write(&state, "inactive\n").unwrap();
        });
        let wd = fx.watchdog(runner);
        let status = wd.set_enabled(false).unwrap();
        assert_eq!(wd.runner.calls(), vec![busctl_call("0")]);
        assert!(!status.running_now);
        assert!(!status.change_needs_reboot);
        assert!(!status.enabled);
        assert!(!fx.state_file().exists());
    }

    #[test]
    fn disable_with_nowayout_runs_no_command() {
        let fx = Fixture::new();
        fx.with_device("active\n", "1\n");
        fx.with_saved();
        let wd = fx.watchdog(FakeRunner::new());
        let status = wd.set_enabled(false).unwrap();
        assert!(wd.runner.calls().is_empty());
        assert!(status.running_now && status.nowayout);
        assert!(status.change_needs_reboot);
        assert!(!fx.state_file().exists());
    }

    #[test]
    fn disable_with_unreadable_state_runs_no_command() {
        let fx = Fixture::new();
        fx.with_device("inactive\n", "0\n");
        // A directory cannot be read as a file: an error other than NotFound.
        fs::remove_file(fx.device().join("state")).unwrap();
        fs::create_dir(fx.device().join("state")).unwrap();
        let wd = fx.watchdog(FakeRunner::new());
        let status = wd.set_enabled(false).unwrap();
        assert!(wd.runner.calls().is_empty());
        assert!(status.change_needs_reboot);
    }

    #[test]
    fn disable_with_unrecognized_nowayout_runs_no_command() {
        let fx = Fixture::new();
        fx.with_device("active\n", "garbage\n");
        let wd = fx.watchdog(FakeRunner::new());
        let status = wd.set_enabled(false).unwrap();
        assert!(wd.runner.calls().is_empty());
        assert!(status.change_needs_reboot);
    }

    #[test]
    fn disable_with_unrecognized_state_runs_no_command() {
        let fx = Fixture::new();
        fx.with_device("", "1\n");
        let wd = fx.watchdog(FakeRunner::new());
        let status = wd.set_enabled(false).unwrap();
        assert!(wd.runner.calls().is_empty());
        assert!(status.change_needs_reboot);
    }

    #[test]
    fn disable_still_active_needs_reboot() {
        let fx = Fixture::new();
        fx.with_device("active\n", "0\n");
        fx.with_saved();
        let runner = FakeRunner::new().expect("busctl", &busctl_args("0"), ok());
        let wd = fx.watchdog(runner);
        let status = wd.set_enabled(false).unwrap();
        assert_eq!(wd.runner.calls(), vec![busctl_call("0")]);
        assert!(status.running_now);
        assert!(status.change_needs_reboot);
    }

    #[test]
    fn apply_at_start_only_when_enabled() {
        let fx = Fixture::new();
        let wd = fx.watchdog(FakeRunner::new());
        wd.apply_at_start().unwrap();
        assert!(wd.runner.calls().is_empty());

        let fx = Fixture::new();
        fx.with_saved();
        let runner = FakeRunner::new()
            .expect("modprobe", &[DRIVER], ok())
            .expect("busctl", &busctl_args("30000000"), ok());
        let wd = fx.watchdog(runner);
        wd.apply_at_start().unwrap();
        assert_eq!(
            wd.runner.calls(),
            vec![modprobe_call(), busctl_call("30000000")]
        );
        wd.runner.assert_done();
    }

    type CallLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

    /// Order-free runner that sleeps inside every call to widen the race.
    struct Recording {
        calls: CallLog,
    }

    impl CommandRunner for Recording {
        fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput, PlatformError> {
            self.calls.lock().unwrap().push((
                program.to_string(),
                args.iter().map(|a| a.to_string()).collect(),
            ));
            std::thread::sleep(std::time::Duration::from_millis(60));
            ok()
        }
    }

    #[test]
    fn concurrent_set_enabled_is_serialized() {
        let fx = Fixture::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let wd = Arc::new(fx.watchdog(Recording {
            calls: Arc::clone(&calls),
        }));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = [true, false]
            .into_iter()
            .map(|enable| {
                let wd = Arc::clone(&wd);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    wd.set_enabled(enable).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let log = calls.lock().unwrap().clone();
        let enable_first = vec![modprobe_call(), busctl_call("30000000"), busctl_call("0")];
        let disable_first = vec![busctl_call("0"), modprobe_call(), busctl_call("30000000")];
        assert!(
            log == enable_first || log == disable_first,
            "operations interleaved: {log:?}"
        );
    }

    fn snapshot(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.path());
        for e in entries {
            let path = e.path();
            if path.is_dir() {
                snapshot(&path, out);
            } else {
                out.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }

    #[test]
    fn system_files_are_never_touched() {
        let fx = Fixture::new();
        fx.with_device("inactive\n", "0\n");
        let root = fx.root();
        fs::create_dir_all(root.join("usr/lib/modprobe.d")).unwrap();
        fs::write(
            root.join("usr/lib/modprobe.d/blacklist.conf"),
            "blacklist sp5100_tco\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("etc/modules-load.d")).unwrap();
        fs::write(root.join("etc/hostname"), "example\n").unwrap();
        let mut before = Vec::new();
        for sub in ["usr", "etc"] {
            snapshot(&root.join(sub), &mut before);
        }
        let runner = FakeRunner::new()
            .expect("modprobe", &[DRIVER], ok())
            .expect("busctl", &busctl_args("30000000"), ok())
            .expect("busctl", &busctl_args("0"), ok());
        let wd = fx.watchdog(runner);
        wd.set_enabled(true).unwrap();
        wd.set_enabled(false).unwrap();
        let mut after = Vec::new();
        for sub in ["usr", "etc"] {
            snapshot(&root.join(sub), &mut after);
        }
        assert_eq!(before, after);
    }
}
