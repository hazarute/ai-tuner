//! Wayland `ext-idle-notify-v1` source. The blocking event loop runs on its
//! own thread and publishes state changes through the shared publisher.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::oneshot;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notification_v1::{
    self, ExtIdleNotificationV1,
};
use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1;

use crate::idle::{Publisher, SourceState};

/// Longest the connection and the first round trip may take before the
/// source is given up.
const WAYLAND_SETUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct WaylandSource {
    stop: Arc<AtomicBool>,
    conn: Connection,
    qh: QueueHandle<State>,
}

impl Drop for WaylandSource {
    fn drop(&mut self) {
        // The loop blocks in dispatch; a sync request wakes it so it sees
        // the stop flag and ends.
        self.stop.store(true, Ordering::SeqCst);
        self.conn.display().sync(&self.qh, ());
        let _ = self.conn.flush();
    }
}

struct State {
    publisher: WaylandPublisher,
    threshold_ms: u64,
}

/// What the event loop publishes through. Once the caller has given up on
/// the source, nothing more gets through: a late `Active` would otherwise
/// hide logind, which is the source in use by then.
#[derive(Clone)]
struct WaylandPublisher {
    publisher: Publisher,
    abandoned: Arc<Mutex<bool>>,
}

impl WaylandPublisher {
    fn new(publisher: Publisher) -> Self {
        Self {
            publisher,
            abandoned: Arc::new(Mutex::new(false)),
        }
    }

    /// Publishes unless abandoned. The check and the publish happen under
    /// one lock, so an abandon cannot fall in between.
    fn set(&self, state: Option<SourceState>) {
        let abandoned = self.abandoned.lock().unwrap_or_else(|e| e.into_inner());
        if !*abandoned {
            self.publisher.set_wayland(state);
        }
    }

    /// Withdraws the state and stops anything further from being published.
    fn abandon(&self) {
        let mut abandoned = self.abandoned.lock().unwrap_or_else(|e| e.into_inner());
        *abandoned = true;
        self.publisher.set_wayland(None);
    }
}

impl WaylandSource {
    /// `None` when there is no Wayland session or the compositor does not
    /// offer the idle-notify protocol.
    pub(crate) async fn start(threshold: Duration, publisher: Publisher) -> Option<WaylandSource> {
        start_with(WAYLAND_SETUP_TIMEOUT, publisher, move |publisher, ready| {
            run(threshold, publisher, ready)
        })
        .await
    }
}

/// Runs `body` on its own thread and waits `timeout` for it to report.
async fn start_with(
    timeout: Duration,
    publisher: Publisher,
    body: impl FnOnce(WaylandPublisher, oneshot::Sender<Option<WaylandSource>>) + Send + 'static,
) -> Option<WaylandSource> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let guarded = WaylandPublisher::new(publisher);
    let thread_publisher = guarded.clone();
    std::thread::Builder::new()
        .name("idle-wayland".into())
        .spawn(move || body(thread_publisher, ready_tx))
        .ok()?;
    match tokio::time::timeout(timeout, ready_rx).await {
        Ok(ready) => ready.ok()?,
        Err(_) => {
            // The setup thread may still finish later; whatever it publishes
            // from now on is dropped.
            guarded.abandon();
            None
        }
    }
}

fn run(
    threshold: Duration,
    publisher: WaylandPublisher,
    ready: oneshot::Sender<Option<WaylandSource>>,
) {
    let Some((mut queue, mut state, source)) = setup(threshold, publisher.clone()) else {
        let _ = ready.send(None);
        return;
    };
    let stop = source.stop.clone();
    if ready.send(Some(source)).is_err() {
        // The caller gave up waiting (setup timeout).
        publisher.abandon();
        return;
    }
    while !stop.load(Ordering::SeqCst) {
        if queue.blocking_dispatch(&mut state).is_err() {
            publisher.set(None);
            return;
        }
    }
}

fn setup(
    threshold: Duration,
    publisher: WaylandPublisher,
) -> Option<(wayland_client::EventQueue<State>, State, WaylandSource)> {
    let conn = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=1, ()).ok()?;
    let notifier: ExtIdleNotifierV1 = globals.bind(&qh, 1..=1, ()).ok()?;
    let threshold_ms = u64::try_from(threshold.as_millis()).unwrap_or(u64::MAX);
    let wl_threshold = u32::try_from(threshold_ms).unwrap_or(u32::MAX);
    // The notification object must stay alive; the compositor owns it from
    // here and it lives until the connection closes.
    let _notification = notifier.get_idle_notification(wl_threshold, &seat, &qh, ());
    let mut state = State {
        publisher,
        threshold_ms,
    };
    // Active first: an `Idled` event arriving during the roundtrip must win.
    state.publisher.set(Some(SourceState::Active));
    if queue.roundtrip(&mut state).is_err() {
        state.publisher.set(None);
        return None;
    }
    let source = WaylandSource {
        stop: Arc::new(AtomicBool::new(false)),
        conn,
        qh,
    };
    Some((queue, state, source))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => {
                let since_unix_ms = now_unix_ms().saturating_sub(state.threshold_ms);
                state
                    .publisher
                    .set(Some(SourceState::Idle { since_unix_ms }));
            }
            ext_idle_notification_v1::Event::Resumed => {
                state.publisher.set(Some(SourceState::Active));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WlCallback);
delegate_noop!(State: ignore ExtIdleNotifierV1);

#[cfg(test)]
mod tests {
    use aituner_platform::Activity;

    use super::*;

    const LOGIND_IDLE: SourceState = SourceState::Idle { since_unix_ms: 7 };

    #[test]
    fn an_abandoned_source_publishes_nothing() {
        let (publisher, rx) = Publisher::new();
        publisher.set_logind(Some(LOGIND_IDLE));
        let wayland = WaylandPublisher::new(publisher);

        wayland.set(Some(SourceState::Active));
        assert_eq!(*rx.borrow(), Activity::Active);

        wayland.abandon();
        assert_eq!(*rx.borrow(), Activity::Idle { since_unix_ms: 7 });
        wayland.set(Some(SourceState::Active));
        wayland.set(Some(SourceState::Idle { since_unix_ms: 1 }));
        assert_eq!(*rx.borrow(), Activity::Idle { since_unix_ms: 7 });
    }

    /// The setup thread of a compositor that answers late, played by a thread
    /// that waits for the test: nothing it publishes after the timeout may
    /// hide logind.
    #[tokio::test]
    async fn a_setup_that_finishes_after_the_timeout_does_not_hide_logind() {
        let (publisher, rx) = Publisher::new();
        publisher.set_logind(Some(LOGIND_IDLE));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (done, finished) = std::sync::mpsc::channel::<()>();

        let source = start_with(
            Duration::from_millis(50),
            publisher,
            move |wayland, ready| {
                wayland.set(Some(SourceState::Active));
                let _ = wait.recv();
                // As the real thread does once its roundtrip comes back.
                wayland.set(Some(SourceState::Active));
                let _ = ready.send(None);
                wayland.set(Some(SourceState::Active));
                let _ = done.send(());
            },
        )
        .await;
        assert!(source.is_none());
        // The abandon withdrew what had been published meanwhile.
        assert_eq!(*rx.borrow(), Activity::Idle { since_unix_ms: 7 });

        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(*rx.borrow(), Activity::Idle { since_unix_ms: 7 });
    }
}
