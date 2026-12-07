//! `aituner-stress`: runs one self-verifying CPU load for a fixed time and
//! prints the report as one JSON line on stdout.
//!
//! The exit code is 0 when every verification passed, 1 when a verification
//! failed or the load could not run on this machine, and 2 for a usage error
//! (including a CPU that does not exist).

use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use aituner_stress::{Pattern, StressError, run};
use clap::{Parser, Subcommand};

/// Longest run the tool accepts, in seconds.
const MAX_SECONDS: u64 = 86_400;

/// Runs a self-verifying CPU load and reports any wrong result.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    load: Load,
}

/// Arguments every load takes.
#[derive(Debug, clap::Args)]
struct Common {
    /// How long to run, in seconds (1 to 86400).
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u64).range(1..=MAX_SECONDS)
    )]
    seconds: u64,
}

#[derive(Debug, Subcommand)]
enum Load {
    /// A short, light computation on one CPU.
    SingleCoreLight {
        #[command(flatten)]
        common: Common,
        /// The CPU to load.
        #[arg(long)]
        cpu: u32,
    },
    /// A long, heavy computation on one CPU.
    SingleCoreHeavy {
        #[command(flatten)]
        common: Common,
        /// The CPU to load.
        #[arg(long)]
        cpu: u32,
    },
    /// A heavy computation on one CPU, or on every CPU when `--cpu` is left out.
    AllCoreHeavy {
        #[command(flatten)]
        common: Common,
        /// The only CPU to load; every CPU when omitted.
        #[arg(long)]
        cpu: Option<u32>,
    },
    /// Alternates between light load and rest on one CPU.
    Transitions {
        #[command(flatten)]
        common: Common,
        /// The CPU to load.
        #[arg(long)]
        cpu: u32,
        /// Length of one load-and-rest cycle, in milliseconds.
        #[arg(long, value_name = "P", value_parser = clap::value_parser!(u64).range(1..))]
        period_ms: u64,
    },
    /// No load at all; only waits.
    Idle {
        #[command(flatten)]
        common: Common,
    },
}

impl Load {
    /// The load to run and for how many seconds.
    fn into_parts(self) -> (Pattern, u64) {
        match self {
            Load::SingleCoreLight { common, cpu } => {
                (Pattern::SingleCoreLight { cpu }, common.seconds)
            }
            Load::SingleCoreHeavy { common, cpu } => {
                (Pattern::SingleCoreHeavy { cpu }, common.seconds)
            }
            Load::AllCoreHeavy { common, cpu } => (
                Pattern::AllCoreHeavy {
                    cpus: cpu.into_iter().collect(),
                },
                common.seconds,
            ),
            Load::Transitions {
                common,
                cpu,
                period_ms,
            } => (Pattern::Transitions { cpu, period_ms }, common.seconds),
            Load::Idle { common } => (Pattern::Idle, common.seconds),
        }
    }
}
fn main() -> ExitCode {
    let cli = Cli::parse();
    let (pattern, seconds) = cli.load.into_parts();
    let cancel = AtomicBool::new(false);
    match run(&pattern, Duration::from_secs(seconds), &cancel) {
        Ok(report) => match serde_json::to_string(&report) {
            Ok(json) => {
                println!("{json}");
                if report.mismatch_count > 0 {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(e) => {
                eprintln!("aituner-stress: cannot write the report: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("aituner-stress: {e}");
            match e {
                StressError::InvalidCpu(_)
                | StressError::ZeroDuration
                | StressError::ZeroPeriod => ExitCode::from(2),
                StressError::Affinity(_) => ExitCode::FAILURE,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(args: &[&str]) -> Pattern {
        let mut argv = vec!["aituner-stress"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
            .expect("arguments parse")
            .load
            .into_parts()
            .0
    }

    fn usage_error(args: &[&str]) -> i32 {
        let mut argv = vec!["aituner-stress"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).expect_err("rejected").exit_code()
    }

    #[test]
    fn each_load_maps_to_its_pattern() {
        assert_eq!(
            pattern(&["single-core-light", "--seconds", "1", "--cpu", "3"]),
            Pattern::SingleCoreLight { cpu: 3 }
        );
        assert_eq!(
            pattern(&["single-core-heavy", "--cpu", "2", "--seconds", "9"]),
            Pattern::SingleCoreHeavy { cpu: 2 }
        );
        assert_eq!(
            pattern(&[
                "transitions",
                "--seconds",
                "5",
                "--cpu",
                "1",
                "--period-ms",
                "200"
            ]),
            Pattern::Transitions {
                cpu: 1,
                period_ms: 200
            }
        );
        assert_eq!(pattern(&["idle", "--seconds", "5"]), Pattern::Idle);
    }

    #[test]
    fn all_core_heavy_takes_one_cpu_or_all() {
        assert_eq!(
            pattern(&["all-core-heavy", "--seconds", "5"]),
            Pattern::AllCoreHeavy { cpus: vec![] }
        );
        assert_eq!(
            pattern(&["all-core-heavy", "--seconds", "5", "--cpu", "4"]),
            Pattern::AllCoreHeavy { cpus: vec![4] }
        );
    }

    #[test]
    fn missing_or_out_of_range_arguments_are_usage_errors() {
        for args in [
            &["single-core-light", "--seconds", "1"][..],
            &["single-core-light", "--cpu", "0"],
            &["transitions", "--seconds", "1", "--cpu", "0"],
            &[
                "transitions",
                "--seconds",
                "1",
                "--cpu",
                "0",
                "--period-ms",
                "0",
            ],
            &["idle", "--seconds", "0"],
            &["idle", "--seconds", "86401"],
            &["idle", "--seconds", "-1"],
            &["no-such-load", "--seconds", "1"],
        ] {
            assert_eq!(usage_error(args), 2, "{args:?}");
        }
    }

    #[test]
    fn seconds_bounds_are_accepted() {
        assert_eq!(pattern(&["idle", "--seconds", "1"]), Pattern::Idle);
        assert_eq!(pattern(&["idle", "--seconds", "86400"]), Pattern::Idle);
    }
}
