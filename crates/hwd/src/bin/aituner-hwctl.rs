//! `aituner-hwctl`: sends one request to a running `aituner-hwd` and prints
//! the answer.
//!
//! The answer is printed as one JSON line on stdout: the response on
//! success, the error otherwise. The exit code is 0 on success, 1 when hwd
//! answers with an error or cannot be reached, and 2 for a usage error.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use aituner_schema::{
    Goal, IPC_VERSION, KnobChange, KnobId, RISK_TEXT, RISK_TEXT_VERSION, Request, RequestEnvelope,
    ResponseBody, ResponseEnvelope,
};
use clap::{Parser, Subcommand, ValueEnum};

/// How long to wait for hwd to answer.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Sends one request to the AI Tuner hardware daemon.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    /// Socket of the daemon.
    #[arg(long, value_name = "PATH", default_value = "/run/aituner/hwd.sock")]
    socket: PathBuf,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Show the daemon status.
    Status,
    /// List the knobs with their factory, last-known-good and current values.
    Knobs,
    /// Read the current telemetry.
    Telemetry,
    /// Set the tuning goal.
    Goal {
        #[arg(value_enum)]
        goal: GoalArg,
    },
    /// Apply a candidate setting, e.g. `apply cpu.co.core3=-5`.
    Apply {
        /// One or more `knob=value` pairs; values are integers.
        #[arg(required = true, value_name = "KNOB=VALUE", value_parser = parse_change)]
        changes: Vec<KnobChange>,
    },
    /// Make the active candidate the last-known-good setting.
    Promote,
    /// Take the active candidate back to the last-known-good setting.
    Revert,
    /// Mark the active candidate as failed.
    Fail {
        /// Why the candidate failed.
        note: String,
    },
    /// Return every knob to its factory value.
    FactoryReset,
    /// Clear a tripped boot-loop guard.
    AckGuard,
    /// Tell the daemon the tuner is still alive.
    Heartbeat,
    /// Show the hardware watchdog, or turn it on or off.
    Watchdog {
        /// `on` or `off`; without it the current state is shown.
        #[arg(value_enum)]
        state: Option<Switch>,
    },
    /// Show the events after a sequence number.
    Events {
        /// Sequence number to list events after.
        #[arg(default_value_t = 0)]
        since: u64,
    },
    /// Show the risk warning and accept writing to real hardware.
    AcceptRisk,
}

/// Goal names as hwd spells them.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
enum GoalArg {
    CoolQuiet,
    CoolPerformance,
    // Also taken, not shown: the former name and `aituner-brainctl`'s spelling.
    #[value(aliases(["push_limits", "push-limits", "highest-performance"]))]
    HighestPerformance,
}

/// The two values of `watchdog`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Switch {
    On,
    Off,
}

impl From<GoalArg> for Goal {
    fn from(g: GoalArg) -> Goal {
        match g {
            GoalArg::CoolQuiet => Goal::CoolQuiet,
            GoalArg::CoolPerformance => Goal::CoolPerformance,
            GoalArg::HighestPerformance => Goal::HighestPerformance,
        }
    }
}

fn parse_change(s: &str) -> Result<KnobChange, String> {
    let (knob, value) = s
        .split_once('=')
        .ok_or_else(|| format!("expected KNOB=VALUE, got `{s}`"))?;
    let knob: KnobId = knob
        .parse()
        .map_err(|e| format!("invalid knob `{knob}`: {e}"))?;
    let value: i32 = value
        .parse()
        .map_err(|e| format!("invalid value `{value}` (an integer is required): {e}"))?;
    Ok(KnobChange { knob, value })
}

impl Cmd {
    fn into_request(self) -> Request {
        match self {
            Cmd::Status => Request::GetStatus,
            Cmd::Knobs => Request::ListKnobs,
            Cmd::Telemetry => Request::ReadTelemetry,
            Cmd::Goal { goal } => Request::SetGoal { goal: goal.into() },
            Cmd::Apply { changes } => Request::ApplyCandidate { changes },
            Cmd::Promote => Request::PromoteCandidate,
            Cmd::Revert => Request::RevertToLkg,
            Cmd::Fail { note } => Request::MarkCandidateFailed { note },
            Cmd::FactoryReset => Request::FactoryReset,
            Cmd::AckGuard => Request::AcknowledgeGuard,
            Cmd::Heartbeat => Request::Heartbeat,
            Cmd::Watchdog { state: None } => Request::GetWatchdog,
            Cmd::Watchdog { state: Some(s) } => Request::SetWatchdog {
                enabled: s == Switch::On,
            },
            Cmd::Events { since } => Request::GetEvents { since_seq: since },
            Cmd::AcceptRisk => Request::AcceptRisk {
                text_version: RISK_TEXT_VERSION,
            },
        }
    }
}

fn confirm_risk_acceptance<R: BufRead, W: Write>(mut reader: R, mut writer: W) -> io::Result<bool> {
    writeln!(writer, "{RISK_TEXT}")?;
    write!(writer, "Type 'yes' to continue: ")?;
    writer.flush()?;
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(false);
    }
    Ok(line.trim() == "yes")
}

fn run_cli<R: BufRead, W: Write>(cli: Cli, reader: R, writer: W) -> ExitCode {
    if matches!(cli.command, Cmd::AcceptRisk) {
        match confirm_risk_acceptance(reader, writer) {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("aituner-hwctl: risk consent not accepted");
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("aituner-hwctl: cannot read confirmation: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let request = RequestEnvelope {
        v: IPC_VERSION,
        id: 1,
        req: cli.command.into_request(),
    };
    match exchange(&cli.socket, &request) {
        Ok((body, ok)) => {
            println!("{body}");
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("aituner-hwctl: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    run_cli(cli, io::stdin().lock(), io::stdout().lock())
}

/// Sends `request` and returns the JSON of the answer's response or error,
/// and whether it was a success.
fn exchange(socket: &Path, request: &RequestEnvelope) -> Result<(String, bool), String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("cannot connect to {}: {e}", socket.display()))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    let mut line = serde_json::to_vec(request).map_err(|e| e.to_string())?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| format!("cannot send the request: {e}"))?;

    let mut answer = String::new();
    BufReader::new(&stream)
        .read_line(&mut answer)
        .map_err(|e| format!("cannot read the answer: {e}"))?;
    if answer.is_empty() {
        return Err("the daemon closed the connection without answering".into());
    }
    let envelope: ResponseEnvelope = serde_json::from_str(answer.trim_end())
        .map_err(|e| format!("unexpected answer {}: {e}", answer.trim_end()))?;
    let (json, ok) = match &envelope.result {
        ResponseBody::Ok(r) => (serde_json::to_string(r), true),
        ResponseBody::Err(e) => (serde_json::to_string(e), false),
    };
    Ok((json.map_err(|e| e.to_string())?, ok))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: &[&str]) -> Request {
        let mut argv = vec!["aituner-hwctl"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
            .expect("arguments parse")
            .command
            .into_request()
    }

    #[test]
    fn the_third_goal_is_set_as_highest_performance() {
        assert_eq!(
            request(&["goal", "highest_performance"]),
            Request::SetGoal {
                goal: Goal::HighestPerformance
            }
        );
    }

    /// The former name and the spelling of `aituner-brainctl` are taken, but
    /// neither help nor an error names them.
    #[test]
    fn other_spellings_of_the_third_goal_are_taken_and_not_shown() {
        for name in ["push_limits", "push-limits", "highest-performance"] {
            let cli = Cli::try_parse_from(["aituner-hwctl", "goal", name]);
            assert_eq!(
                cli.ok().map(|cli| cli.command.into_request()),
                Some(Request::SetGoal {
                    goal: Goal::HighestPerformance
                }),
                "{name}"
            );
        }
        for value in ["--help", "nothing"] {
            let shown = Cli::try_parse_from(["aituner-hwctl", "goal", value])
                .unwrap_err()
                .to_string();
            assert!(shown.contains("highest_performance"), "{shown}");
            for hidden in ["push", "highest-performance"] {
                assert!(!shown.contains(hidden), "{shown}");
            }
        }
    }

    #[test]
    fn watchdog_without_value_reads_the_state() {
        assert_eq!(request(&["watchdog"]), Request::GetWatchdog);
    }

    #[test]
    fn watchdog_on_and_off_set_the_state() {
        assert_eq!(
            request(&["watchdog", "on"]),
            Request::SetWatchdog { enabled: true }
        );
        assert_eq!(
            request(&["watchdog", "off"]),
            Request::SetWatchdog { enabled: false }
        );
    }

    #[test]
    fn watchdog_rejects_other_values_with_usage_error() {
        for args in [&["watchdog", "maybe"][..], &["watchdog", "on", "off"]] {
            let mut argv = vec!["aituner-hwctl"];
            argv.extend_from_slice(args);
            let err = Cli::try_parse_from(argv).expect_err("rejected");
            assert_eq!(err.exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn hwctl_accept_risk_needs_yes() {
        use std::io::Cursor;

        assert_eq!(
            request(&["accept-risk"]),
            Request::AcceptRisk {
                text_version: aituner_schema::RISK_TEXT_VERSION,
            }
        );

        for answer in ["", "no\n", "y\n", "YES\n", "yes please\n"] {
            let mut out = Vec::new();
            let accepted = confirm_risk_acceptance(Cursor::new(answer), &mut out).unwrap();
            assert!(!accepted, "unexpectedly accepted {answer:?}");
            let printed = String::from_utf8(out).unwrap();
            assert!(printed.contains(aituner_schema::RISK_TEXT), "{printed}");
        }

        for answer in ["yes\n", "  yes  \n"] {
            let mut out = Vec::new();
            let accepted = confirm_risk_acceptance(Cursor::new(answer), &mut out).unwrap();
            assert!(accepted, "expected acceptance for {answer:?}");
            let printed = String::from_utf8(out).unwrap();
            assert!(printed.contains(aituner_schema::RISK_TEXT), "{printed}");
        }

        // Declining must not touch the daemon socket at all; accepting sends AcceptRisk.
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("hwd.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let cli_no = Cli {
            socket: sock.clone(),
            command: Cmd::AcceptRisk,
        };
        let mut out = Vec::new();
        assert_eq!(
            run_cli(cli_no, Cursor::new("no\n"), &mut out),
            ExitCode::FAILURE
        );
        listener.set_nonblocking(true).unwrap();
        assert!(
            listener.accept().is_err(),
            "declined accept-risk must not connect to socket"
        );

        listener.set_nonblocking(false).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_line = String::new();
            BufReader::new(&stream).read_line(&mut req_line).unwrap();
            let env: RequestEnvelope = serde_json::from_str(req_line.trim_end()).unwrap();
            assert_eq!(
                env.req,
                Request::AcceptRisk {
                    text_version: RISK_TEXT_VERSION
                }
            );
            let resp = ResponseEnvelope {
                v: IPC_VERSION,
                id: Some(env.id),
                result: ResponseBody::Ok(aituner_schema::Response::Done),
            };
            let mut bytes = serde_json::to_vec(&resp).unwrap();
            bytes.push(b'\n');
            stream.write_all(&bytes).unwrap();
        });
        let cli_yes = Cli {
            socket: sock,
            command: Cmd::AcceptRisk,
        };
        let mut out = Vec::new();
        assert_eq!(
            run_cli(cli_yes, Cursor::new("yes\n"), &mut out),
            ExitCode::SUCCESS
        );
        server.join().unwrap();
    }
}
