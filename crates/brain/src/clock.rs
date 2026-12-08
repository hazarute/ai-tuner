//! Time as the brain sees it, so that tests need not wait.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aituner_ai::BoxFuture;

/// The source of the current time and of waiting.
pub trait Clock: Send + Sync {
    /// Milliseconds since the Unix epoch.
    fn now_unix_ms(&self) -> u64;

    /// Waits for `d`.
    fn sleep(&self, d: Duration) -> BoxFuture<'_, ()>;
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The clock of the computer.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    /// A time before 1970 counts as 0.
    fn now_unix_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, millis)
    }

    fn sleep(&self, d: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// A clock for tests: sleeping moves the time forward at once. Clones share
/// the same time.
#[derive(Debug, Clone, Default)]
pub struct ManualClock(Arc<AtomicU64>);

impl ManualClock {
    pub fn new(start_unix_ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(start_unix_ms)))
    }

    /// Moves the time forward by `d`.
    pub fn advance(&self, d: Duration) {
        self.0.fetch_add(millis(d), Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    fn sleep(&self, d: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.advance(d);
            tokio::task::yield_now().await;
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[tokio::test]
    async fn manual_clock_sleep_advances_and_yields() {
        let clock = ManualClock::new(1_000);
        let shared = clock.clone();
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let other = tokio::spawn(async move { flag.store(true, Ordering::SeqCst) });

        clock.sleep(Duration::from_secs(3600)).await;

        assert_eq!(shared.now_unix_ms(), 3_601_000);
        assert!(ran.load(Ordering::SeqCst), "sleep did not yield");
        other.await.unwrap();
        shared.advance(Duration::from_millis(5));
        assert_eq!(clock.now_unix_ms(), 3_601_005);
    }
}
