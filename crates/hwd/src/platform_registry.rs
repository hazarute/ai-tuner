//! Which operating-system integration hwd uses for a configured platform
//! selection.

use std::path::Path;
use std::sync::Arc;

use aituner_platform::{KernelLog, NoKernelLog, SleepEvents, WatchdogControl};

use crate::config::PlatformSelect;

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
    _state_dir: &Path,
    _watchdog_timeout_s: u64,
) -> Platform {
    match sel {
        PlatformSelect::None => Platform::none(),
        PlatformSelect::Auto => auto().await,
    }
}

#[cfg(target_os = "linux")]
async fn auto() -> Platform {
    use aituner_platform_linux::{JournalKernelLog, LogindSleepEvents, RealRunner};

    let sleep: Option<Box<dyn SleepEvents>> = match LogindSleepEvents::connect().await {
        Ok(events) => Some(Box::new(events)),
        Err(e) => {
            eprintln!("hwd: no sleep notifications, running without sleep protection: {e}");
            None
        }
    };
    Platform {
        kernel_log: Box::new(JournalKernelLog::new(RealRunner)),
        sleep,
        watchdog: None,
    }
}

#[cfg(not(target_os = "linux"))]
async fn auto() -> Platform {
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
