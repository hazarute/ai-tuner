//! Linux implementation of the AI Tuner platform contract.

pub mod command;
pub mod cpu_usage;
pub mod idle;
mod idle_logind;
mod idle_wayland;
pub mod kernel_log;
mod sleep;
pub mod topology;
pub mod watchdog;

pub use command::{CommandOutput, CommandRunner, RealRunner};
pub use cpu_usage::ProcStatUsage;
pub use idle::{IdleMonitor, SourceState, combine};
pub use kernel_log::{JournalKernelLog, classify, parse_journal_json, previous_boot_id};
pub use sleep::{AwakeGuard, LogindSleepEvents};
pub use topology::SysfsTopology;
pub use watchdog::LinuxWatchdog;
