//! Operating-system independent platform contract for AI Tuner.
//!
//! Traits and types only, plus empty implementations for platforms that
//! offer nothing.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

pub use aituner_schema::{KernelError, KernelErrorKind, WatchdogStatus};

/// A boxed future, for traits that need to stay object safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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

    /// Names the current boot: the same until the computer restarts, and
    /// different after it. `None` means it cannot be told.
    fn boot_id(&self) -> Option<String> {
        None
    }
}

/// One physical CPU core and the logical CPUs (SMT threads) it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalCore {
    /// `index` is the number CPU modules give their per-core knobs (`cpu.co.core{index}`).
    pub index: u32,
    pub logical_cpus: Vec<u32>,
    pub package: u32,
    pub core_id: u32,
    pub l3_id: Option<u32>,
}

/// CPU layout of the machine.
pub trait Topology {
    fn physical_cores(&self) -> Result<Vec<PhysicalCore>, PlatformError>;
}

/// How busy the processors were over a stretch of time.
#[derive(Debug, Clone, PartialEq)]
pub struct CpuUtilisation {
    /// All logical CPUs together: 0.0 is all idle, 1.0 is all busy.
    pub whole: f64,
    /// The busiest logical CPU on its own, on the same scale.
    pub busiest: f64,
    /// Busy share per logical CPU number (the `N` of `cpuN`), on the same
    /// scale. Empty where the source cannot tell per CPU; a CPU with no time
    /// elapsed, or absent at the previous reading, is omitted.
    pub cpus: BTreeMap<u32, f64>,
}

/// How much the computer is used: the busy share of its processors.
///
/// Where a platform cannot tell, it offers no such source at all; that is
/// different from a computer that is idle.
pub trait CpuUsage: Send + Sync {
    /// The utilisation since the previous call of this method on this source.
    /// `Ok(None)` when there is nothing to compare with yet (the first call,
    /// or counters that started over) or no time passed.
    fn since_last_reading(&self) -> Result<Option<CpuUtilisation>, PlatformError>;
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

/// Storage for secrets such as API keys, kept by the operating system.
///
/// Implementations must never put a secret value into an error message.
pub trait SecretStore: Send + Sync {
    /// The stored secret of `account`, or `None` if there is none.
    fn get<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<Option<String>, PlatformError>>;
    /// Stores `secret` for `account`, replacing any earlier value.
    fn set<'a>(
        &'a self,
        account: &'a str,
        secret: &'a str,
    ) -> BoxFuture<'a, Result<(), PlatformError>>;
    /// Removes the secret of `account`. A missing secret is not an error.
    fn delete<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<(), PlatformError>>;
}

/// Secret store for platforms without one: nothing is ever stored.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSecretStore;

fn no_secret_store<T>() -> Result<T, PlatformError> {
    Err(PlatformError::Unsupported(
        "secret storage is not available".into(),
    ))
}

impl SecretStore for NoSecretStore {
    fn get<'a>(
        &'a self,
        _account: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, PlatformError>> {
        Box::pin(async { Ok(None) })
    }
    fn set<'a>(
        &'a self,
        _account: &'a str,
        _secret: &'a str,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async { no_secret_store() })
    }
    fn delete<'a>(&'a self, _account: &'a str) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async { no_secret_store() })
    }
}

/// In-memory secret store for tests.
#[derive(Default)]
pub struct MemorySecretStore {
    secrets: Mutex<HashMap<String, String>>,
}

impl std::fmt::Debug for MemorySecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MemorySecretStore(***)")
    }
}

impl MemorySecretStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.secrets.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SecretStore for MemorySecretStore {
    fn get<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<Option<String>, PlatformError>> {
        Box::pin(async move { Ok(self.lock().get(account).cloned()) })
    }
    fn set<'a>(
        &'a self,
        account: &'a str,
        secret: &'a str,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            self.lock().insert(account.to_owned(), secret.to_owned());
            Ok(())
        })
    }
    fn delete<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            self.lock().remove(account);
            Ok(())
        })
    }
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
        assert_eq!(NoKernelLog.boot_id(), None);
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

    #[tokio::test]
    async fn memory_store_round_trip() {
        let store = MemorySecretStore::default();
        assert_eq!(store.get("a").await, Ok(None));
        store.set("a", "test-key-not-real").await.unwrap();
        assert_eq!(store.get("a").await, Ok(Some("test-key-not-real".into())));
        store.set("a", "second").await.unwrap();
        assert_eq!(store.get("a").await, Ok(Some("second".into())));
        assert_eq!(store.get("b").await, Ok(None));
        store.delete("a").await.unwrap();
        assert_eq!(store.get("a").await, Ok(None));
        store.delete("a").await.unwrap();
        assert!(!format!("{store:?}").contains("second"));
    }

    #[tokio::test]
    async fn no_secret_store_get_is_none() {
        assert_eq!(NoSecretStore.get("a").await, Ok(None));
        assert!(matches!(
            NoSecretStore.set("a", "x").await,
            Err(PlatformError::Unsupported(_))
        ));
        assert!(matches!(
            NoSecretStore.delete("a").await,
            Err(PlatformError::Unsupported(_))
        ));
    }
}
