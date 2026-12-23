//! Testing only while the user is away.

use std::sync::Arc;

use aituner_ai::BoxFuture;
use aituner_platform::{Activity, PlatformError};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::bench::{CancelToken, Interrupt};

/// Where the brain learns whether the user is at the computer.
pub trait ActivitySource: Send + Sync {
    /// A receiver that always holds the latest activity.
    fn subscribe(&self) -> watch::Receiver<Activity>;
}

/// Keeps the computer from going to sleep.
pub trait AwakeLock: Send + Sync {
    /// The computer stays awake until the returned value is dropped.
    fn acquire<'a>(&'a self, why: &'a str) -> BoxFuture<'a, Result<Box<dyn Send>, PlatformError>>;
}

/// Lets tests run only while the user is away.
pub struct IdleGate {
    activity: Arc<dyn ActivitySource>,
    awake: Arc<dyn AwakeLock>,
}

impl IdleGate {
    pub fn new(activity: Arc<dyn ActivitySource>, awake: Arc<dyn AwakeLock>) -> Self {
        Self { activity, awake }
    }

    /// Whether the user is known to be away right now.
    pub fn is_idle(&self) -> bool {
        is_away(&self.activity.subscribe().borrow())
    }

    /// Whether the user is known to be at the computer right now.
    pub fn is_active(&self) -> bool {
        matches!(*self.activity.subscribe().borrow(), Activity::Active)
    }

    /// Returns once the user is away. An unknown activity does not count,
    /// and neither does a source that has gone away.
    pub async fn wait_idle(&self) {
        let mut activity = self.activity.subscribe();
        let gone = activity
            .wait_for(|now| matches!(now, Activity::Idle { .. }))
            .await
            .is_err();
        if gone {
            std::future::pending::<()>().await;
        }
    }

    /// Keeps the computer awake without waiting for the user to be away or
    /// watching for the user: for a test the user asked for with the computer
    /// in use.
    pub async fn keep_awake(&self, why: &str) -> Result<Box<dyn Send>, PlatformError> {
        self.awake.acquire(why).await
    }

    /// Keeps the computer awake and watches for the user coming back.
    pub async fn hold(&self, why: &str) -> Result<IdleHold, PlatformError> {
        let awake = self.awake.acquire(why).await?;
        let token = CancelToken::new();
        let mut activity = self.activity.subscribe();
        // A user who is already back must not wait for the watcher to run.
        if !is_away(&activity.borrow()) {
            token.cancel(Interrupt::UserReturned);
        }
        let cancel = token.clone();
        let watcher = tokio::spawn(async move {
            // This also ends when the source goes away. Nobody could tell
            // then when the user returns, so that cancels too. So does a
            // state that is no longer known to be away.
            let _ = activity.wait_for(|now| !is_away(now)).await;
            cancel.cancel(Interrupt::UserReturned);
        });
        Ok(IdleHold {
            token,
            watcher,
            _awake: awake,
        })
    }
}

/// Only a known idle state says the user is away.
fn is_away(activity: &Activity) -> bool {
    matches!(activity, Activity::Idle { .. })
}

/// A period of testing while the user is away. Dropping it lets the computer
/// sleep again and stops watching the user.
pub struct IdleHold {
    token: CancelToken,
    watcher: JoinHandle<()>,
    _awake: Box<dyn Send>,
}

impl IdleHold {
    /// Cancelled with [`Interrupt::UserReturned`] when the user comes back, or
    /// when the activity source goes away.
    pub fn cancel_token(&self) -> CancelToken {
        self.token.clone()
    }
}

impl Drop for IdleHold {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}
