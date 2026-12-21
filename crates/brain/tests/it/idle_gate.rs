//! The gate that lets tests run only while the user is away.

use std::sync::Arc;
use std::time::Duration;

use aituner_brain::{CancelToken, IdleGate, Interrupt};
use aituner_platform::Activity;
use tokio::time::timeout;

use crate::support::{FakeActivity, FakeAwake};

const SHORT: Duration = Duration::from_millis(100);
const LONG: Duration = Duration::from_secs(5);
const IDLE: Activity = Activity::Idle { since_unix_ms: 1 };

fn gate(now: Activity) -> (Arc<FakeActivity>, Arc<FakeAwake>, IdleGate) {
    let user = Arc::new(FakeActivity::new(now));
    let awake = Arc::new(FakeAwake::default());
    let gate = IdleGate::new(user.clone(), awake.clone());
    (user, awake, gate)
}

async fn cancelled(token: &CancelToken) -> Option<Interrupt> {
    let wait = async {
        while token.reason().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(LONG, wait).await.ok()?;
    token.reason()
}

#[tokio::test]
async fn wait_idle_ignores_unknown() {
    let (user, _, gate) = gate(Activity::Unknown);
    let waiting = gate.wait_idle();
    tokio::pin!(waiting);
    assert!(timeout(SHORT, &mut waiting).await.is_err());
    user.set(Activity::Active);
    assert!(timeout(SHORT, &mut waiting).await.is_err());

    user.set(IDLE);

    timeout(LONG, waiting).await.expect("idle is seen");
}

#[tokio::test]
async fn vanished_activity_source_is_never_idle() {
    struct Closed;
    impl aituner_brain::ActivitySource for Closed {
        fn subscribe(&self) -> tokio::sync::watch::Receiver<Activity> {
            tokio::sync::watch::channel(Activity::Unknown).1
        }
    }
    let gate = IdleGate::new(Arc::new(Closed), Arc::new(FakeAwake::default()));

    assert!(timeout(SHORT, gate.wait_idle()).await.is_err());
    // Nobody can tell when the user returns, so testing must not go on.
    let hold = gate.hold("test").await.unwrap();
    assert_eq!(
        cancelled(&hold.cancel_token()).await,
        Some(Interrupt::UserReturned)
    );
}

#[tokio::test]
async fn hold_keeps_awake_until_dropped() {
    let (user, awake, gate) = gate(IDLE);

    let hold = gate.hold("test").await.unwrap();

    assert_eq!((awake.taken(), awake.held()), (1, 1));
    assert_eq!(hold.cancel_token().reason(), None);
    let token = hold.cancel_token();
    drop(hold);
    assert_eq!(awake.held(), 0);
    let stopped_watching = async {
        while user.listeners() > 0 {
            tokio::task::yield_now().await;
        }
    };
    timeout(LONG, stopped_watching)
        .await
        .expect("the watcher ends");
    user.set(Activity::Active);
    assert_eq!(token.reason(), None);
}

#[tokio::test]
async fn hold_while_user_is_active_is_cancelled_at_once() {
    let (_user, _, gate) = gate(Activity::Active);

    let hold = gate.hold("test").await.unwrap();

    assert_eq!(hold.cancel_token().reason(), Some(Interrupt::UserReturned));
}

/// A source that lost track of the user (its state became unknown) cannot
/// vouch that the user is away: the testing stops as if they had come back.
#[tokio::test]
async fn hold_is_cancelled_when_the_activity_becomes_unknown() {
    let (user, _, gate) = gate(IDLE);
    let hold = gate.hold("test").await.unwrap();
    assert_eq!(hold.cancel_token().reason(), None);

    user.set(Activity::Unknown);

    assert_eq!(
        cancelled(&hold.cancel_token()).await,
        Some(Interrupt::UserReturned)
    );
}

#[tokio::test]
async fn hold_while_activity_is_unknown_is_cancelled_at_once() {
    let (_user, _, gate) = gate(Activity::Unknown);

    let hold = gate.hold("test").await.unwrap();

    assert_eq!(hold.cancel_token().reason(), Some(Interrupt::UserReturned));
}

#[test]
fn is_idle_follows_the_activity() {
    let (user, _, gate) = gate(IDLE);
    assert!(gate.is_idle());
    user.set(Activity::Active);
    assert!(!gate.is_idle());
    user.set(Activity::Unknown);
    assert!(!gate.is_idle());
    user.set(IDLE);
    assert!(gate.is_idle());
}
