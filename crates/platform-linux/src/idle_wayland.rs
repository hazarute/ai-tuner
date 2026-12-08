//! Wayland `ext-idle-notify-v1` source. The blocking event loop runs on its
//! own thread and publishes state changes through the shared publisher.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    publisher: Publisher,
    threshold_ms: u64,
}

impl WaylandSource {
    /// `None` when there is no Wayland session or the compositor does not
    /// offer the idle-notify protocol.
    pub(crate) async fn start(threshold: Duration, publisher: Publisher) -> Option<WaylandSource> {
        let (ready_tx, ready_rx) = oneshot::channel();
        let thread_publisher = publisher.clone();
        std::thread::Builder::new()
            .name("idle-wayland".into())
            .spawn(move || run(threshold, thread_publisher, ready_tx))
            .ok()?;
        match tokio::time::timeout(WAYLAND_SETUP_TIMEOUT, ready_rx).await {
            Ok(ready) => ready.ok()?,
            Err(_) => {
                // The setup thread may still finish later; it notices the
                // closed channel and withdraws its state.
                publisher.set_wayland(None);
                None
            }
        }
    }
}

fn run(threshold: Duration, publisher: Publisher, ready: oneshot::Sender<Option<WaylandSource>>) {
    let Some((mut queue, mut state, source)) = setup(threshold, publisher.clone()) else {
        let _ = ready.send(None);
        return;
    };
    let stop = source.stop.clone();
    if ready.send(Some(source)).is_err() {
        // The caller gave up waiting (setup timeout).
        publisher.set_wayland(None);
        return;
    }
    while !stop.load(Ordering::SeqCst) {
        if queue.blocking_dispatch(&mut state).is_err() {
            publisher.set_wayland(None);
            return;
        }
    }
}

fn setup(
    threshold: Duration,
    publisher: Publisher,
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
    state.publisher.set_wayland(Some(SourceState::Active));
    if queue.roundtrip(&mut state).is_err() {
        state.publisher.set_wayland(None);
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
                    .set_wayland(Some(SourceState::Idle { since_unix_ms }));
            }
            ext_idle_notification_v1::Event::Resumed => {
                state.publisher.set_wayland(Some(SourceState::Active));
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
