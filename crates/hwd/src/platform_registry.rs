//! Which operating-system integration hwd uses for a configured platform
//! selection.

use std::path::Path;
use std::sync::Arc;

use aituner_platform::{KernelLog, NoKernelLog, SleepEvents, WatchdogControl};

use crate::config::PlatformSelect;

/// Reads the CPU topology beneath the supplied filesystem root.
#[cfg(target_os = "linux")]
pub fn cpu_cores(root: &Path) -> Result<Vec<aituner_platform::PhysicalCore>, String> {
    use aituner_platform::Topology;
    aituner_platform_linux::SysfsTopology::new(root)
        .physical_cores()
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "linux"))]
pub fn cpu_cores(_root: &Path) -> Result<Vec<aituner_platform::PhysicalCore>, String> {
    Err("CPU topology unavailable".into())
}

/// The operating-system services hwd can use. A service the platform does
/// not offer is `None`.
pub struct Platform {
    pub kernel_log: Box<dyn KernelLog>,
    pub sleep: Option<Box<dyn SleepEvents>>,
    pub watchdog: Option<Arc<dyn WatchdogControl>>,
}

impl Platform {
    /// A platform that offers nothing.
    fn none() -> Platform {
        Platform {
            kernel_log: Box::new(NoKernelLog),
            sleep: None,
            watchdog: None,
        }
    }
}

/// Builds the platform for `sel`.
///
/// `Auto` uses the integration of the running operating system. Where there
/// is none, it gives the same result as `None`.
pub async fn platform_for(
    sel: PlatformSelect,
    state_dir: &Path,
    watchdog_timeout_s: u64,
) -> Platform {
    match sel {
        PlatformSelect::None => Platform::none(),
        PlatformSelect::Auto => auto(state_dir, watchdog_timeout_s).await,
    }
}

#[cfg(target_os = "linux")]
async fn auto(state_dir: &Path, watchdog_timeout_s: u64) -> Platform {
    use aituner_platform_linux::{JournalKernelLog, LinuxWatchdog, LogindSleepEvents, RealRunner};

    let sleep: Option<Box<dyn SleepEvents>> = match LogindSleepEvents::connect().await {
        Ok(events) => Some(Box::new(events)),
        Err(e) => {
            eprintln!("hwd: no sleep notifications, running without sleep protection: {e}");
            None
        }
    };
    let watchdog: Option<Arc<dyn WatchdogControl>> = match watchdog_timeout_s.checked_mul(1_000_000)
    {
        Some(timeout_us) => Some(Arc::new(LinuxWatchdog::new(
            "/".into(),
            state_dir.join("watchdog.json"),
            timeout_us,
            RealRunner,
        ))),
        None => {
            eprintln!(
                "hwd: watchdog timeout of {watchdog_timeout_s} s is too large, running without hardware watchdog control"
            );
            None
        }
    };
    Platform {
        kernel_log: Box::new(JournalKernelLog::new(RealRunner)),
        sleep,
        watchdog,
    }
}

#[cfg(not(target_os = "linux"))]
async fn auto(_state_dir: &Path, _watchdog_timeout_s: u64) -> Platform {
    Platform::none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn platform_none_runs_no_command() {
        let p = platform_for(PlatformSelect::None, Path::new("/nonexistent"), 30).await;
        assert!(p.sleep.is_none());
        assert!(p.watchdog.is_none());
        assert_eq!(p.kernel_log.scan_previous_boot(), Ok(None));
    }
}
