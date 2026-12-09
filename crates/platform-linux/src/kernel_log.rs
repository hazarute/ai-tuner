//! Reading the previous boot's kernel log through journalctl.

use std::path::PathBuf;

use crate::command::CommandRunner;
use aituner_platform::{BootScan, KernelError, KernelErrorKind, KernelLog, PlatformError};

/// Where the kernel says which boot this is.
const BOOT_ID_FILE: &str = "/proc/sys/kernel/random/boot_id";

/// Decides whether a kernel log line is a hardware error worth reporting.
pub fn classify(message: &str) -> Option<KernelErrorKind> {
    if message.contains("NVRM: Xid") {
        return Some(KernelErrorKind::NvidiaXid {
            xid: parse_xid(message),
        });
    }
    if message.to_lowercase().contains("machine check")
        || message.starts_with("mce: [Hardware Error]")
    {
        return Some(KernelErrorKind::Mce);
    }
    None
}

/// Reads the number from `Xid (<device>): <number>`.
fn parse_xid(message: &str) -> Option<u32> {
    let after = message.split_once("Xid (")?.1;
    let rest = after.split_once(')')?.1.trim_start_matches([':', ' ']);
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Reads `journalctl -o json` output, one JSON object per line, and keeps the
/// lines that classify as hardware errors. Unreadable lines are skipped.
pub fn parse_journal_json(text: &str) -> Vec<KernelError> {
    text.lines().filter_map(parse_line).collect()
}

fn parse_line(line: &str) -> Option<KernelError> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = match value.get("MESSAGE")? {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(items) => {
            let bytes: Option<Vec<u8>> = items
                .iter()
                .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect();
            String::from_utf8_lossy(&bytes?).into_owned()
        }
        _ => return None,
    };
    let micros: u64 = match value.get("__REALTIME_TIMESTAMP")? {
        serde_json::Value::String(s) => s.parse().ok()?,
        serde_json::Value::Number(n) => n.as_u64()?,
        _ => return None,
    };
    let kind = classify(&message)?;
    Some(KernelError {
        kind,
        at_unix_ms: micros / 1000,
        cpu: parse_cpu(&message),
        line: message,
    })
}

/// Reads the number from `CPU <n>` or `CPU: <n>`.
fn parse_cpu(message: &str) -> Option<u32> {
    let mut rest = message;
    while let Some(at) = rest.find("CPU") {
        let before_ok = rest[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let after = &rest[at + 3..];
        if before_ok {
            let digits_at = after.trim_start_matches(':').trim_start();
            let consumed_sep = after.len() - digits_at.len();
            // Only a bare space or `: ` may separate the word from the number.
            if consumed_sep > 0 {
                let digits: String = digits_at.chars().take_while(char::is_ascii_digit).collect();
                if let Ok(n) = digits.parse() {
                    return Some(n);
                }
            }
        }
        rest = after;
    }
    None
}

/// Finds the id of the boot right before the current one (`index == -1`).
pub fn previous_boot_id(list_boots_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(list_boots_json).ok()?;
    value
        .as_array()?
        .iter()
        .find(|boot| boot.get("index").and_then(serde_json::Value::as_i64) == Some(-1))?
        .get("boot_id")?
        .as_str()
        .map(str::to_string)
}

/// Kernel log source backed by `journalctl`.
pub struct JournalKernelLog<R: CommandRunner> {
    runner: R,
    boot_id_file: PathBuf,
}

impl<R: CommandRunner> JournalKernelLog<R> {
    pub fn new(runner: R) -> Self {
        Self {
            runner,
            boot_id_file: BOOT_ID_FILE.into(),
        }
    }

    /// Reads the id of the current boot from `path` instead of the kernel.
    pub fn with_boot_id_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.boot_id_file = path.into();
        self
    }

    fn journalctl(&self, args: &[&str]) -> Result<String, PlatformError> {
        let output = self.runner.run("journalctl", args)?;
        if output.status != 0 {
            return Err(PlatformError::Command {
                program: "journalctl".into(),
                message: format!("exit code {}: {}", output.status, output.stderr.trim()),
            });
        }
        Ok(output.stdout)
    }
}

impl<R: CommandRunner> KernelLog for JournalKernelLog<R> {
    fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
        let boots = self.journalctl(&["--list-boots", "-o", "json", "--no-pager"])?;
        let Some(boot_id) = previous_boot_id(&boots) else {
            return Ok(None);
        };
        let log = self.journalctl(&[
            "-k",
            "-b",
            &boot_id,
            "-o",
            "json",
            "--all",
            "--output-fields=MESSAGE,__REALTIME_TIMESTAMP",
            "--no-pager",
        ])?;
        Ok(Some(BootScan {
            boot_id,
            errors: parse_journal_json(&log),
        }))
    }

    fn errors_since(&self, since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError> {
        let since = format!("--since=@{}", since_unix_ms / 1000);
        let log = self.journalctl(&[
            "-k",
            "-b",
            "0",
            "-o",
            "json",
            "--all",
            "--output-fields=MESSAGE,__REALTIME_TIMESTAMP",
            "--no-pager",
            &since,
        ])?;
        let mut errors = parse_journal_json(&log);
        errors.retain(|e| e.at_unix_ms >= since_unix_ms);
        Ok(errors)
    }

    fn boot_id(&self) -> Option<String> {
        let text = std::fs::read_to_string(&self.boot_id_file).ok()?;
        let id = text.trim();
        (!id.is_empty()).then(|| id.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, FakeRunner};

    const FIXTURE: &str = include_str!("../tests/fixtures/journal_previous_boot.jsonl");
    const BOOTS: &str = include_str!("../tests/fixtures/list_boots.json");

    #[test]
    fn classifier_ignores_known_false_positives() {
        for line in [
            "MCE: In-kernel MCE decoding enabled.",
            "r8169 0000:02:00.0 eth0: RTL8125B, 00:00:5e:00:53:01, XID 641, IRQ 50",
            "pcieport 0000:00:01.1: AER: [Hardware Error]: Corrected error received",
            "some driver xid value",
        ] {
            assert_eq!(classify(line), None, "{line}");
        }
    }

    #[test]
    fn classifier_finds_mce() {
        for line in [
            "mce: [Hardware Error]: Machine check events logged",
            "[Hardware Error]: CPU 3: Machine Check: 0 Bank 5: bea0000000000108",
            "Machine Check Exception: 4 Bank 5",
        ] {
            assert_eq!(classify(line), Some(KernelErrorKind::Mce), "{line}");
        }
    }

    #[test]
    fn classifier_finds_xid() {
        assert_eq!(
            classify("NVRM: Xid (PCI:0000:01:00): 79, pid=1234, GPU has fallen off the bus."),
            Some(KernelErrorKind::NvidiaXid { xid: Some(79) })
        );
        assert_eq!(
            classify("NVRM: Xid (PCI:0000:01:00): bozuk"),
            Some(KernelErrorKind::NvidiaXid { xid: None })
        );
    }

    #[test]
    fn parse_reads_fixture() {
        let errors = parse_journal_json(FIXTURE);
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].kind, KernelErrorKind::Mce);
        assert_eq!(errors[0].at_unix_ms, 1_700_000_002_123);
        assert_eq!(errors[1].kind, KernelErrorKind::NvidiaXid { xid: Some(79) });
        assert_eq!(errors[1].at_unix_ms, 1_700_000_003_999);
        assert!(errors[1].line.starts_with("NVRM: Xid"));
    }

    #[test]
    fn message_as_byte_array_is_decoded() {
        let bytes: Vec<String> = "Machine Check Exception: 4 Bank 5"
            .bytes()
            .map(|b| b.to_string())
            .collect();
        let line = format!(
            r#"{{"__REALTIME_TIMESTAMP":"5000","MESSAGE":[{}]}}"#,
            bytes.join(",")
        );
        let errors = parse_journal_json(&line);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, KernelErrorKind::Mce);
        assert_eq!(errors[0].at_unix_ms, 5);
        assert_eq!(errors[0].line, "Machine Check Exception: 4 Bank 5");
    }

    #[test]
    fn previous_boot_id_found_and_missing() {
        assert_eq!(
            previous_boot_id(BOOTS).as_deref(),
            Some("00000000000000000000000000000002")
        );
        assert_eq!(previous_boot_id(r#"[{"index":0,"boot_id":"x"}]"#), None);
        assert_eq!(previous_boot_id("not json"), None);
    }

    fn ok(stdout: &str) -> Result<CommandOutput, PlatformError> {
        Ok(CommandOutput {
            status: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
        })
    }

    const LIST: [&str; 4] = ["--list-boots", "-o", "json", "--no-pager"];

    #[test]
    fn scan_runs_exact_commands() {
        let runner = FakeRunner::new()
            .expect("journalctl", &LIST, ok(BOOTS))
            .expect(
                "journalctl",
                &[
                    "-k",
                    "-b",
                    "00000000000000000000000000000002",
                    "-o",
                    "json",
                    "--all",
                    "--output-fields=MESSAGE,__REALTIME_TIMESTAMP",
                    "--no-pager",
                ],
                ok(FIXTURE),
            );
        let log = JournalKernelLog::new(runner);
        let scan = log.scan_previous_boot().unwrap().unwrap();
        assert_eq!(scan.boot_id, "00000000000000000000000000000002");
        assert_eq!(scan.errors.len(), 2);
        assert_eq!(log.runner.calls().len(), 2);
    }

    #[test]
    fn scan_without_previous_boot_is_none() {
        let runner =
            FakeRunner::new().expect("journalctl", &LIST, ok(r#"[{"index":0,"boot_id":"x"}]"#));
        let log = JournalKernelLog::new(runner);
        assert_eq!(log.scan_previous_boot(), Ok(None));
        assert_eq!(log.runner.calls().len(), 1);
    }

    #[test]
    fn scan_command_failure_is_error() {
        let runner = FakeRunner::new().expect(
            "journalctl",
            &LIST,
            Ok(CommandOutput {
                status: 1,
                stdout: String::new(),
                stderr: "boom\n".into(),
            }),
        );
        let log = JournalKernelLog::new(runner);
        assert!(matches!(
            log.scan_previous_boot(),
            Err(PlatformError::Command { ref program, ref message })
                if program == "journalctl" && message.contains("boom")
        ));
    }

    fn current_args(since: &str) -> [&str; 9] {
        [
            "-k",
            "-b",
            "0",
            "-o",
            "json",
            "--all",
            "--output-fields=MESSAGE,__REALTIME_TIMESTAMP",
            "--no-pager",
            since,
        ]
    }

    #[test]
    fn errors_since_runs_exact_command() {
        let runner = FakeRunner::new().expect(
            "journalctl",
            &current_args("--since=@1700000000"),
            ok(FIXTURE),
        );
        let log = JournalKernelLog::new(runner);
        let errors = log.errors_since(1_700_000_000_500).unwrap();
        assert_eq!(errors.len(), 2);
        assert_eq!(log.runner.calls().len(), 1);
    }

    #[test]
    fn errors_since_drops_older_entries() {
        let runner = FakeRunner::new().expect(
            "journalctl",
            &current_args("--since=@1700000003"),
            ok(FIXTURE),
        );
        let log = JournalKernelLog::new(runner);
        let errors = log.errors_since(1_700_000_003_000).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, KernelErrorKind::NvidiaXid { xid: Some(79) });
        let runner = FakeRunner::new().expect(
            "journalctl",
            &current_args("--since=@1700000000"),
            ok(FIXTURE),
        );
        let log = JournalKernelLog::new(runner);
        assert_eq!(log.errors_since(1_700_000_000_999).unwrap().len(), 2);
    }

    #[test]
    fn errors_since_command_failure_is_error() {
        let runner = FakeRunner::new().expect(
            "journalctl",
            &current_args("--since=@1700000000"),
            Ok(CommandOutput {
                status: 1,
                stdout: String::new(),
                stderr: "boom\n".into(),
            }),
        );
        let log = JournalKernelLog::new(runner);
        assert!(matches!(
            log.errors_since(1_700_000_000_500),
            Err(PlatformError::Command { ref program, ref message })
                if program == "journalctl" && message.contains("boom")
        ));
    }

    #[test]
    fn mce_cpu_number_is_read() {
        for (line, cpu) in [
            (
                "[Hardware Error]: CPU 3: Machine Check: 0 Bank 5: bea0000000000108",
                Some(3),
            ),
            (
                "mce: [Hardware Error]: CPU: 12 Machine check events logged",
                Some(12),
            ),
            ("mce: [Hardware Error]: Machine check events logged", None),
        ] {
            let json = serde_json::json!({"__REALTIME_TIMESTAMP": "5000", "MESSAGE": line});
            let errors = parse_journal_json(&json.to_string());
            assert_eq!(errors.len(), 1, "{line}");
            assert_eq!(errors[0].cpu, cpu, "{line}");
        }
    }

    /// Reads this computer's real current-boot kernel log (read only) and
    /// checks that nothing in a healthy log is reported. Run by hand.
    #[test]
    #[ignore]
    fn real_current_boot_has_no_false_positive() {
        let log = JournalKernelLog::new(crate::command::RealRunner);
        let errors = log.errors_since(0).unwrap();
        println!("current boot: {} classified lines", errors.len());
        assert!(errors.is_empty());
    }

    /// Reads this computer's real previous-boot kernel log (read only) and
    /// checks that nothing in a healthy log is reported. Run by hand.
    #[test]
    #[ignore]
    fn real_previous_boot_has_no_false_positive() {
        let log = JournalKernelLog::new(crate::command::RealRunner);
        match log.scan_previous_boot().unwrap() {
            Some(scan) => {
                println!(
                    "previous boot found, {} classified lines",
                    scan.errors.len()
                );
                assert!(scan.errors.is_empty());
            }
            None => println!("no previous boot"),
        }
    }

    #[test]
    fn boot_id_is_what_the_kernel_says() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("boot_id");
        let log = JournalKernelLog::new(FakeRunner::default()).with_boot_id_file(&file);
        assert_eq!(log.boot_id(), None);
        std::fs::write(&file, "\n").unwrap();
        assert_eq!(log.boot_id(), None);
        std::fs::write(&file, "0f6c2a9e-boot\n").unwrap();
        assert_eq!(log.boot_id().as_deref(), Some("0f6c2a9e-boot"));
    }
}
