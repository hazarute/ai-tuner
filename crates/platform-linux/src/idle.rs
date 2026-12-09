//! Idle detection. The Wayland idle-notify protocol is preferred; logind's
//! idle hint is the fallback when no compositor source is available.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_platform::{Activity, PlatformError};
use tokio::sync::watch;

use crate::idle_logind::LogindSource;
use crate::idle_wayland::WaylandSource;

/// Shortest idle threshold the monitor accepts.
const MIN_THRESHOLD: Duration = Duration::from_secs(1);

/// What one source reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    Idle { since_unix_ms: u64 },
    Active,
}

/// Merges the sources. Wayland decides alone when it is present; logind is
/// only consulted when Wayland is missing.
pub fn combine(wayland: Option<SourceState>, logind: Option<SourceState>) -> Activity {
    match wayland.or(logind) {
        Some(SourceState::Idle { since_unix_ms }) => Activity::Idle { since_unix_ms },
        Some(SourceState::Active) => Activity::Active,
        None => Activity::Unknown,
    }
}

#[derive(Default)]
struct Sources {
    wayland: Option<SourceState>,
    logind: Option<SourceState>,
}

/// Shared by both sources: stores their state and publishes the combination.
#[derive(Clone)]
pub(crate) struct Publisher {
    sources: Arc<Mutex<Sources>>,
    tx: Arc<watch::Sender<Activity>>,
}

impl Publisher {
    pub(crate) fn new() -> (Self, watch::Receiver<Activity>) {
        let (tx, rx) = watch::channel(Activity::Unknown);
        let publisher = Publisher {
            sources: Arc::new(Mutex::new(Sources::default())),
            tx: Arc::new(tx),
        };
        (publisher, rx)
    }

    fn update(&self, change: impl FnOnce(&mut Sources)) {
        let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut sources);
        let activity = combine(sources.wayland, sources.logind);
        self.tx.send_if_modified(|current| {
            let changed = *current != activity;
            *current = activity;
            changed
        });
    }

    pub(crate) fn set_wayland(&self, state: Option<SourceState>) {
        self.update(|s| s.wayland = state);
    }

    pub(crate) fn set_logind(&self, state: Option<SourceState>) {
        self.update(|s| s.logind = state);
    }
}

/// Watches whether the user is at the computer.
pub struct IdleMonitor {
    rx: watch::Receiver<Activity>,
    _wayland: Option<WaylandSource>,
    _logind: Option<LogindSource>,
}

impl IdleMonitor {
    /// Starts both sources. Succeeds when neither is available; `current`
    /// is then `Unknown` and [`IdleMonitor::has_source`] is false. Fails only
    /// for a threshold shorter than one second.
    pub async fn start(threshold: Duration) -> Result<IdleMonitor, PlatformError> {
        if threshold < MIN_THRESHOLD {
            return Err(PlatformError::Unsupported(
                "idle threshold must be at least 1 s".into(),
            ));
        }
        let (publisher, rx) = Publisher::new();
        let wayland = WaylandSource::start(threshold, publisher.clone()).await;
        let logind = LogindSource::start(threshold, publisher).await;
        Ok(IdleMonitor {
            rx,
            _wayland: wayland,
            _logind: logind,
        })
    }

    /// True when at least one source (Wayland or logind) started. Without
    /// one, `current` stays `Unknown` forever.
    pub fn has_source(&self) -> bool {
        self._wayland.is_some() || self._logind.is_some()
    }

    pub fn current(&self) -> Activity {
        *self.rx.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<Activity> {
        self.rx.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: SourceState = SourceState::Idle {
        since_unix_ms: 1000,
    };

    #[test]
    fn unknown_when_no_source() {
        assert_eq!(combine(None, None), Activity::Unknown);
    }

    #[test]
    fn wayland_decides_when_present() {
        assert_eq!(
            combine(Some(IDLE), Some(SourceState::Active)),
            Activity::Idle {
                since_unix_ms: 1000
            }
        );
    }

    #[test]
    fn wayland_active_overrides_logind_idle() {
        assert_eq!(
            combine(Some(SourceState::Active), Some(IDLE)),
            Activity::Active
        );
    }

    #[test]
    fn logind_used_when_wayland_missing() {
        assert_eq!(
            combine(None, Some(IDLE)),
            Activity::Idle {
                since_unix_ms: 1000
            }
        );
        assert_eq!(combine(None, Some(SourceState::Active)), Activity::Active);
    }

    #[tokio::test]
    async fn zero_threshold_is_error() {
        assert!(IdleMonitor::start(Duration::ZERO).await.is_err());
    }

    #[tokio::test]
    async fn sub_second_threshold_is_error() {
        let err = IdleMonitor::start(Duration::from_millis(999))
            .await
            .err()
            .expect("999 ms is rejected");
        assert!(matches!(err, PlatformError::Unsupported(_)), "{err:?}");
    }

    #[tokio::test]
    #[ignore = "talks to the real session bus and compositor"]
    async fn real_session_reports_something() {
        let monitor = IdleMonitor::start(Duration::from_secs(60)).await.unwrap();
        assert_ne!(monitor.current(), Activity::Unknown);
        println!("{:?}", monitor.current());
    }

    #[tokio::test]
    #[ignore = "needs the user to leave the machine untouched, then touch it"]
    async fn real_wayland_idle_after_threshold() {
        let monitor = IdleMonitor::start(Duration::from_secs(10)).await.unwrap();
        let rx = monitor.subscribe();
        let wait = |want_idle: bool| {
            let mut rx = rx.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(60), async move {
                    loop {
                        let idle = matches!(*rx.borrow_and_update(), Activity::Idle { .. });
                        if idle == want_idle {
                            return;
                        }
                        rx.changed().await.unwrap();
                    }
                })
                .await
            }
        };
        wait(true).await.expect("never became idle");
        wait(false).await.expect("never became active again");
    }
}
