//! Reading the previous boot's kernel log through journalctl.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::command::CommandRunner;
use aituner_platform::{BootScan, KernelError, KernelErrorKind, KernelLog, PlatformError};

/// Where the kernel says which boot this is.
const BOOT_ID_FILE: &str = "/proc/sys/kernel/random/boot_id";

// The lines of the kernel over a machine check, in versions 7.0 and 7.4:
// `mce_log` (arch/x86/kernel/cpu/mce/core.c) announces it. After that, in a
// work of its own, either `amd_decode_mce` (drivers/edac/mce_amd.c) decodes it
// or `__print_mce` (core.c) prints its registers.
const ANNOUNCED: &str = "mce: [Hardware Error]: Machine check events logged";
const DECODED: &str = "[Hardware Error]: ";
const REGISTERS: &str = "mce: [Hardware Error]: ";

/// The units of `smca_long_names` (mce_amd.c) that each core has to itself.
/// The CPU of an error in any other one only is the CPU that read it.
const CORE_UNITS: [&str; 6] = [
    "Load Store Unit",
    "Instruction Fetch Unit",
    "L2 Cache",
    "Decode Unit",
    "Execution Unit",
    "Floating Point Unit",
];

/// Longest time between the lines of one error.
const ONE_ERROR: Duration = Duration::from_secs(10);

/// An error announced less than this ago may still be in decoding.
const FRESH: Duration = Duration::from_secs(2);

/// How long such an error is waited for, once.
const DECODING: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    FRESH
};

/// Decides whether a kernel log line is a hardware error worth reporting.
pub fn classify(message: &str) -> Option<KernelErrorKind> {
    if message.contains("NVRM: Xid") {
        return Some(KernelErrorKind::NvidiaXid {
            xid: parse_xid(message),
        });
    }
    if message.to_lowercase().contains("machine check")
        || message.starts_with("mce: [Hardware Error]")
        || is_decoded_status(message)
    {
        return Some(KernelErrorKind::Mce);
    }
    None
}

/// Whether `message` begins as the status line of `amd_decode_mce` does:
/// `[Hardware Error]: CPU:3 (1a:44:0) MC1_STATUS[...`. It is printed in pieces,
/// so its end proves nothing.
fn is_decoded_status(message: &str) -> bool {
    let bank = |rest: &str| {
        let (cpu, rest) = rest.split_once(" (")?;
        let (_, rest) = rest.split_once(") MC")?;
        let (bank, _) = rest.split_once("_STATUS[")?;
        let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        (number(cpu) && number(bank)).then_some(())
    };
    let rest = message.strip_prefix(DECODED);
    rest.and_then(|rest| rest.strip_prefix("CPU:"))
        .and_then(bank)
        .is_some()
}

/// The unit that `decode_smca_error` says the error was in.
fn unit_of(message: &str) -> Option<&str> {
    let (unit, _) = message
        .strip_prefix(DECODED)?
        .split_once(" Ext. Error Code: ")?;
    Some(unit)
}

/// Whether `message` is one of the lines that `__print_mce` prints after the
/// one with the CPU.
fn is_register_line(message: &str) -> bool {
    let rest = message.strip_prefix(REGISTERS);
    rest.is_some_and(|rest| {
        let begins = ["RIP", "TSC ", "PROCESSOR ", "Run the above"];
        begins.iter().any(|begin| rest.starts_with(begin))
    })
}

/// Reads the number from `Xid (<device>): <number>`.
fn parse_xid(message: &str) -> Option<u32> {
    let after = message.split_once("Xid (")?.1;
    let rest = after.split_once(')')?.1.trim_start_matches([':', ' ']);
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Reads `journalctl -o json` output, one JSON object per line, and keeps the
/// hardware errors in it. Unreadable lines are skipped. The lines about one
/// machine check are one error: it has the time of the first of them, and the
/// CPU and the text of the one that names a CPU.
pub fn parse_journal_json(text: &str) -> Vec<KernelError> {
    let mut errors: Vec<KernelError> = Vec::new();
    // Where the machine check that further lines are about is in `errors`, and
    // when its line came.
    let mut named: Option<(usize, u64)> = None;
    for (at_ms, message) in text.lines().filter_map(parse_line) {
        let near = |then: u64| u128::from(at_ms.abs_diff(then)) <= ONE_ERROR.as_millis();
        let last = named.filter(|(_, then)| near(*then));
        if let (Some(unit), Some((last, _))) = (unit_of(&message), last) {
            if !CORE_UNITS.contains(&unit) {
                errors[last].cpu = None;
            }
            continue;
        }
        let Some(kind) = classify(&message) else {
            continue;
        };
        if is_register_line(&message) {
            if last.is_some() {
                continue;
            }
            named = Some((errors.len(), at_ms));
        }
        let error = KernelError {
            cpu: parse_cpu(&message),
            kind,
            at_unix_ms: at_ms,
            line: message,
        };
        if error.kind != KernelErrorKind::Mce || error.cpu.is_none() {
            errors.push(error);
            continue;
        }
        // Errors are decoded in the order they were announced in.
        let announced = errors
            .iter()
            .position(|e| e.line == ANNOUNCED && near(e.at_unix_ms));
        let at = match announced {
            Some(at) => {
                errors[at].cpu = error.cpu;
                errors[at].line = error.line;
                at
            }
            None => {
                errors.push(error);
                errors.len() - 1
            }
        };
        named = Some((at, at_ms));
    }
    errors
}

/// The time in Unix milliseconds and the message of a journal entry.
fn parse_line(line: &str) -> Option<(u64, String)> {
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
    Some((micros / 1000, message))
}

/// Reads the number from `CPU <n>`, `CPU: <n>` or `CPU:<n>`.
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
            // Only a colon and spaces may separate the word from the number.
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
        let mut errors = self.errors_of_this_boot(since_unix_ms)?;
        if errors.iter().any(is_being_decoded) {
            std::thread::sleep(DECODING);
            errors = self.errors_of_this_boot(since_unix_ms)?;
        }
        Ok(errors)
    }

    fn boot_id(&self) -> Option<String> {
        let text = std::fs::read_to_string(&self.boot_id_file).ok()?;
        let id = text.trim();
        (!id.is_empty()).then(|| id.to_owned())
    }
}

/// Whether the kernel only just announced `error`: the lines that name its CPU
/// may still come.
fn is_being_decoded(error: &KernelError) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let logged = Duration::from_millis(error.at_unix_ms);
    error.line == ANNOUNCED && now.saturating_sub(logged) < FRESH
}

impl<R: CommandRunner> JournalKernelLog<R> {
    /// The errors of this boot whose first line was logged at or after
    /// `since_unix_ms`. The log is read from a little earlier on: a later line
    /// of an error that began before then is no new one.
    fn errors_of_this_boot(&self, since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError> {
        let from = (since_unix_ms / 1000).saturating_sub(ONE_ERROR.as_secs());
        let since = format!("--since=@{from}");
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
            &current_args("--since=@1699999990"),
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
            &current_args("--since=@1699999993"),
            ok(FIXTURE),
        );
        let log = JournalKernelLog::new(runner);
        let errors = log.errors_since(1_700_000_003_000).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, KernelErrorKind::NvidiaXid { xid: Some(79) });
        let runner = FakeRunner::new().expect(
            "journalctl",
            &current_args("--since=@1699999990"),
            ok(FIXTURE),
        );
        let log = JournalKernelLog::new(runner);
        assert_eq!(log.errors_since(1_700_000_000_999).unwrap().len(), 2);
    }

    #[test]
    fn errors_since_command_failure_is_error() {
        let runner = FakeRunner::new().expect(
            "journalctl",
            &current_args("--since=@1699999990"),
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

    /// What kernel 7.0 and 7.4 print over one corrected error of a CPU of
    /// family 1Ah: `mce_log` in arch/x86/kernel/cpu/mce/core.c first, then
    /// `amd_decode_mce`, `decode_smca_error` and `amd_decode_err_code` in
    /// drivers/edac/mce_amd.c.
    fn decoded(cpu: u32, bank: u32, unit: &str) -> Vec<String> {
        vec![
            "mce: [Hardware Error]: Machine check events logged".into(),
            "[Hardware Error]: Corrected error, no action required.".into(),
            format!(
                "[Hardware Error]: CPU:{cpu} (1a:44:0) MC{bank}_STATUS[-|CE|MiscV|AddrV|-|TCC|SyndV|CECC|-|-|-]: 0x9c2040000001010b"
            ),
            "[Hardware Error]: Error Addr: 0x0000000000d9d2c0".into(),
            "[Hardware Error]: IPID: 0x000100b000000000, Syndrome: 0x000000004a000000".into(),
            format!("[Hardware Error]: {unit} Ext. Error Code: 1"),
            "[Hardware Error]: cache level: L1, tx: INSN, mem-tx: IRD".into(),
        ]
    }

    /// `lines` in the journal, the first at `at_ms` and each later one a
    /// millisecond after the one before.
    fn journal(at_ms: u64, lines: &[String]) -> String {
        let line = |(n, message): (u64, &String)| {
            let micros = ((at_ms + n) * 1000).to_string();
            serde_json::json!({"__REALTIME_TIMESTAMP": micros, "MESSAGE": message}).to_string()
        };
        let lines: Vec<String> = (0..).zip(lines).map(line).collect();
        lines.join("\n")
    }

    fn found(at_ms: u64, lines: &[String]) -> Vec<(u64, Option<u32>)> {
        let errors = parse_journal_json(&journal(at_ms, lines));
        assert!(errors.iter().all(|e| e.kind == KernelErrorKind::Mce));
        errors.iter().map(|e| (e.at_unix_ms, e.cpu)).collect()
    }

    #[test]
    fn a_decoded_machine_check_is_one_error_and_names_its_cpu() {
        let lines = decoded(3, 1, "Instruction Fetch Unit");
        assert_eq!(found(5000, &lines), [(5000, Some(3))]);
        // Left over from before the start of the kernel: nothing announces it.
        assert_eq!(found(5000, &lines[1..]), [(5001, Some(3))]);
        // The line is printed in pieces, so it may be cut anywhere.
        let cut = ["[Hardware Error]: CPU:11 (1a:44:0) MC5_STATUS[-|CE|MiscV".to_owned()];
        assert_eq!(found(5000, &cut), [(5000, Some(11))]);
    }

    #[test]
    fn two_machine_checks_stay_two_however_their_lines_mix() {
        let one = decoded(3, 1, "Instruction Fetch Unit");
        let two = decoded(12, 5, "Execution Unit");
        let apart = [one.clone(), two.clone()].concat();
        assert_eq!(found(5000, &apart), [(5000, Some(3)), (5007, Some(12))]);
        // Both are announced before the first is decoded.
        let mixed = [&one[..1], &two[..1], &one[1..], &two[1..]].concat();
        assert_eq!(found(5000, &mixed), [(5000, Some(3)), (5001, Some(12))]);
    }

    #[test]
    fn a_machine_check_outside_the_cores_names_none() {
        for unit in ["Unified Memory Controller", "L3 Cache", "Coherent Station"] {
            let lines = decoded(0, 21, unit);
            assert_eq!(found(5000, &lines), [(5000, None)], "{unit}");
        }
        for unit in [
            "Load Store Unit",
            "Instruction Fetch Unit",
            "L2 Cache",
            "Decode Unit",
            "Execution Unit",
            "Floating Point Unit",
        ] {
            let lines = decoded(6, 0, unit);
            assert_eq!(found(5000, &lines), [(5000, Some(6))], "{unit}");
        }
    }

    /// `__print_mce` of kernel 7.0 and 7.4, where nothing decodes the error.
    #[test]
    fn the_lines_of_an_undecoded_machine_check_are_one_error() {
        let lines: Vec<String> = [
            "mce: [Hardware Error]: Machine check events logged",
            "mce: [Hardware Error]: CPU 3: Machine Check: 0 Bank 5: bea0000000000108",
            "mce: [Hardware Error]: RIP !INEXACT! 10:<ffffffff81000000> {foo+0x0/0x10}",
            "mce: [Hardware Error]: TSC 0 ADDR 1ffff81000000 SYND 4d000000 IPID 500b000000000",
            "mce: [Hardware Error]: PROCESSOR 2:b40f40 TIME 1700000000 SOCKET 0 APIC 6 microcode b404023",
        ]
        .map(str::to_owned)
        .into();
        assert_eq!(found(5000, &lines), [(5000, Some(3))]);
        // Without its first line the rest still says that there was one.
        assert_eq!(found(5000, &lines[3..]).len(), 1);
    }

    #[test]
    fn a_machine_check_of_an_unknown_core_is_still_an_error() {
        let lines = decoded(3, 1, "Instruction Fetch Unit");
        assert_eq!(found(5000, &lines[..2]), [(5000, None)]);
    }

    #[test]
    fn hardware_errors_of_other_sources_stay_out() {
        for line in [
            "{1}[Hardware Error]: CPU:3 (1a:44:0) MC1_STATUS[-|CE]: 0x9c2040000001010b",
            "{1}[Hardware Error]: Hardware error from APEI Generic Hardware Error Source: 1",
            "pcieport 0000:00:01.1: AER: [Hardware Error]: CPU:3 (1a:44:0) MC1_STATUS[",
            "[Hardware Error]: Corrected error, no action required.",
            "[Hardware Error]: Instruction Fetch Unit Ext. Error Code: 1",
            "[Hardware Error]: cache level: L1, tx: INSN, mem-tx: IRD",
        ] {
            assert_eq!(found(5000, &[line.to_owned()]), [], "{line}");
        }
    }

    fn now_ms() -> u64 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        u64::try_from(now.unwrap().as_millis()).unwrap()
    }

    fn since_arg(since_ms: u64) -> String {
        format!("--since=@{}", since_ms / 1000 - 10)
    }

    #[test]
    fn an_error_that_is_being_decoded_is_read_again() {
        let now = now_ms();
        let lines = decoded(3, 1, "Instruction Fetch Unit");
        let since = since_arg(now - 500);
        let args = current_args(&since);
        let runner = FakeRunner::new()
            .expect("journalctl", &args, ok(&journal(now, &lines[..1])))
            .expect("journalctl", &args, ok(&journal(now, &lines)));
        let log = JournalKernelLog::new(runner);
        let errors = log.errors_since(now - 500).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!((errors[0].at_unix_ms, errors[0].cpu), (now, Some(3)));
        log.runner.assert_done();
    }

    #[test]
    fn an_error_that_is_never_decoded_is_read_twice_at_most() {
        let now = now_ms();
        let lines = decoded(3, 1, "Instruction Fetch Unit");
        let since = since_arg(now - 500);
        let args = current_args(&since);
        let half = journal(now, &lines[..1]);
        let runner = FakeRunner::new()
            .expect("journalctl", &args, ok(&half))
            .expect("journalctl", &args, ok(&half));
        let log = JournalKernelLog::new(runner);
        assert_eq!(log.errors_since(now - 500).unwrap().len(), 1);
        log.runner.assert_done();
    }

    /// The first look saw the error already, without its CPU.
    #[test]
    fn a_line_decoded_after_a_look_is_no_second_error() {
        let lines = decoded(3, 1, "Instruction Fetch Unit");
        let since = since_arg(1_700_000_000_001);
        let text = journal(1_700_000_000_000, &lines);
        let runner = FakeRunner::new().expect("journalctl", &current_args(&since), ok(&text));
        let log = JournalKernelLog::new(runner);
        assert_eq!(log.errors_since(1_700_000_000_001), Ok(Vec::new()));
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
