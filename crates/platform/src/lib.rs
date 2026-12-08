//! Operating-system independent platform contract for AI Tuner.
//!
//! Traits and types only, plus empty implementations for platforms that
//! offer nothing.

use std::future::Future;
use std::pin::Pin;

pub use aituner_schema::{KernelError, KernelErrorKind, WatchdogStatus};

/// Failure of a platform operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    #[error("i/o error: {0}")]
    Io(String),
    #[error("command {program} failed: {message}")]
    Command { program: String, message: String },
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error("cannot parse: {0}")]
    Parse(String),
}

/// Hardware errors found in one boot's kernel log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootScan {
    pub boot_id: String,
    pub errors: Vec<KernelError>,
}

/// Access to the kernel log of earlier boots.
pub trait KernelLog: Send + Sync {
    /// Scans the previous boot. `None` means there is no previous boot.
    fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError>;

    /// Hardware errors of the current boot logged at or after `since_unix_ms`.
    fn errors_since(&self, since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError>;
}

/// One physical CPU core and the logical CPUs (SMT threads) it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalCore {
    /// Position in (package, core id) order. This is not the number a
    /// curve-optimizer knob uses.
    pub index: u32,
    pub logical_cpus: Vec<u32>,
}

/// CPU layout of the machine.
pub trait Topology {
    fn physical_cores(&self) -> Result<Vec<PhysicalCore>, PlatformError>;
}

/// Whether the user is at the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle { since_unix_ms: u64 },
    Active,
    Unknown,
}

/// Power state transitions of the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepEvent {
    GoingToSleep,
    Resumed,
}

/// Stream of sleep and resume notifications.
pub trait SleepEvents: Send {
    /// Waits for the next event. `None` means the stream has ended.
    fn next(&mut self) -> Pin<Box<dyn Future<Output = Option<SleepEvent>> + Send + '_>>;
    /// Tells the system that preparations for sleep are finished.
    fn ready_for_sleep(&mut self);
}

/// Control of the hardware watchdog timer.
pub trait WatchdogControl: Send + Sync {
    fn status(&self) -> Result<WatchdogStatus, PlatformError>;
    fn set_enabled(&self, enabled: bool) -> Result<WatchdogStatus, PlatformError>;
    /// Restores the saved on/off choice when the daemon starts.
    fn apply_at_start(&self) -> Result<(), PlatformError>;
}

/// Kernel log source for platforms without one: there is never a previous boot.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoKernelLog;

impl KernelLog for NoKernelLog {
    fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
        Ok(None)
    }

    fn errors_since(&self, _since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError> {
        Ok(vec![])
    }
}

/// Watchdog control for platforms without one: every operation is unsupported.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoWatchdog;

fn unsupported<T>() -> Result<T, PlatformError> {
    Err(PlatformError::Unsupported(
        "watchdog control is not available".into(),
    ))
}

impl WatchdogControl for NoWatchdog {
    fn status(&self) -> Result<WatchdogStatus, PlatformError> {
        unsupported()
    }
    fn set_enabled(&self, _enabled: bool) -> Result<WatchdogStatus, PlatformError> {
        unsupported()
    }
    fn apply_at_start(&self) -> Result<(), PlatformError> {
        unsupported()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_platform_types_behave() {
        assert_eq!(NoKernelLog.scan_previous_boot(), Ok(None));
        assert_eq!(NoKernelLog.errors_since(0), Ok(vec![]));
        assert!(matches!(
            NoWatchdog.status(),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(matches!(
            NoWatchdog.set_enabled(true),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(matches!(
            NoWatchdog.apply_at_start(),
            Err(PlatformError::Unsupported(_))
        ));
    }
}
