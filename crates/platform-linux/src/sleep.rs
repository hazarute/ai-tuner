//! Sleep notifications and sleep blocking through logind.
//!
//! A delay inhibitor gives the daemon time to finish its work when the
//! computer is about to sleep. A block inhibitor keeps the computer awake
//! while a test is running.

use std::future::Future;
use std::os::fd::OwnedFd;
use std::pin::Pin;

use aituner_platform::{PlatformError, SleepEvent, SleepEvents};
use zbus::export::futures_core::Stream;
use zbus::proxy::{Builder, CacheProperties};
use zbus::{Connection, Proxy, proxy::SignalStream};

const DEST: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const IFACE: &str = "org.freedesktop.login1.Manager";
const WHO: &str = "AI Tuner";

/// The part of logind that this file uses. The real one talks D-Bus; tests
/// use a fake.
pub(crate) trait Login1: Send {
    /// Takes an inhibitor lock. The lock lasts as long as the returned file
    /// descriptor stays open.
    fn inhibit(
        &self,
        what: &str,
        who: &str,
        why: &str,
        mode: &str,
    ) -> impl Future<Output = Result<OwnedFd, PlatformError>> + Send;

    /// Waits for the next `PrepareForSleep` signal and returns its flag.
    /// `None` means the signal stream has ended.
    fn next_prepare_for_sleep(&mut self) -> impl Future<Output = Option<bool>> + Send;
}

fn dbus_err(e: zbus::Error) -> PlatformError {
    PlatformError::Io(format!("logind: {e}"))
}

/// logind over the system bus.
pub(crate) struct ZbusLogin1 {
    proxy: Proxy<'static>,
    signals: Pin<Box<SignalStream<'static>>>,
}

impl ZbusLogin1 {
    pub(crate) async fn connect() -> Result<ZbusLogin1, PlatformError> {
        let conn = Connection::system().await.map_err(dbus_err)?;
        let proxy: Proxy<'static> = Builder::new(&conn)
            .destination(DEST)
            .map_err(dbus_err)?
            .path(PATH)
            .map_err(dbus_err)?
            .interface(IFACE)
            .map_err(dbus_err)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(dbus_err)?;
        let signals = proxy
            .receive_signal("PrepareForSleep")
            .await
            .map_err(dbus_err)?;
        Ok(ZbusLogin1 {
            proxy,
            signals: Box::pin(signals),
        })
    }
}

impl Login1 for ZbusLogin1 {
    async fn inhibit(
        &self,
        what: &str,
        who: &str,
        why: &str,
        mode: &str,
    ) -> Result<OwnedFd, PlatformError> {
        let fd: zbus::zvariant::OwnedFd = self
            .proxy
            .call("Inhibit", &(what, who, why, mode))
            .await
            .map_err(dbus_err)?;
        Ok(fd.into())
    }

    async fn next_prepare_for_sleep(&mut self) -> Option<bool> {
        loop {
            let msg = std::future::poll_fn(|cx| self.signals.as_mut().poll_next(cx)).await?;
            if let Some(going_to_sleep) = parse_prepare_for_sleep(&msg) {
                return Some(going_to_sleep);
            }
        }
    }
}

/// Reads the flag of a `PrepareForSleep` signal. A body that cannot be read
/// is reported, because a lost signal would leave a candidate setting on the
/// hardware during sleep.
fn parse_prepare_for_sleep(msg: &zbus::Message) -> Option<bool> {
    match msg.body().deserialize::<bool>() {
        Ok(flag) => Some(flag),
        Err(e) => {
            eprintln!("PrepareForSleep signal could not be read: {e}");
            None
        }
    }
}

/// Event logic shared by the real and the fake logind.
pub(crate) struct SleepCore<L: Login1> {
    login: L,
    inhibitor: Option<OwnedFd>,
}

impl<L: Login1> SleepCore<L> {
    /// Takes the delay inhibitor. Fails when logind refuses it.
    pub(crate) async fn new(login: L) -> Result<SleepCore<L>, PlatformError> {
        let inhibitor = take_delay_inhibitor(&login).await?;
        Ok(SleepCore {
            login,
            inhibitor: Some(inhibitor),
        })
    }

    async fn next(&mut self) -> Option<SleepEvent> {
        if self.login.next_prepare_for_sleep().await? {
            return Some(SleepEvent::GoingToSleep);
        }
        if self.inhibitor.is_none() {
            match take_delay_inhibitor(&self.login).await {
                Ok(fd) => self.inhibitor = Some(fd),
                Err(e) => eprintln!("sleep inhibitor could not be taken again: {e}"),
            }
        }
        Some(SleepEvent::Resumed)
    }

    fn ready_for_sleep(&mut self) {
        self.inhibitor = None;
    }
}

async fn take_delay_inhibitor<L: Login1>(login: &L) -> Result<OwnedFd, PlatformError> {
    login
        .inhibit("sleep", WHO, "take back a candidate setting", "delay")
        .await
}

/// Sleep notifications from the real logind.
pub struct LogindSleepEvents {
    core: SleepCore<ZbusLogin1>,
}

impl LogindSleepEvents {
    /// Connects to the system bus and takes the delay inhibitor.
    pub async fn connect() -> Result<LogindSleepEvents, PlatformError> {
        let login = ZbusLogin1::connect().await?;
        Ok(LogindSleepEvents {
            core: SleepCore::new(login).await?,
        })
    }
}

impl SleepEvents for LogindSleepEvents {
    fn next(&mut self) -> Pin<Box<dyn Future<Output = Option<SleepEvent>> + Send + '_>> {
        Box::pin(self.core.next())
    }

    fn ready_for_sleep(&mut self) {
        self.core.ready_for_sleep();
    }
}

/// Keeps the computer from going to sleep, also from idling, while alive.
#[derive(Debug)]
pub struct AwakeGuard {
    _lock: OwnedFd,
}

impl AwakeGuard {
    /// Blocks sleep and idle on the real system bus.
    pub async fn acquire(why: &str) -> Result<AwakeGuard, PlatformError> {
        let login = ZbusLogin1::connect().await?;
        AwakeGuard::acquire_with(&login, why).await
    }

    pub(crate) async fn acquire_with<L: Login1>(
        login: &L,
        why: &str,
    ) -> Result<AwakeGuard, PlatformError> {
        let lock = login.inhibit("sleep:idle", WHO, why, "block").await?;
        Ok(AwakeGuard { _lock: lock })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};

    use tokio::sync::mpsc;

    use super::*;

    #[derive(Default)]
    struct FakeState {
        calls: Vec<[String; 4]>,
        fail_next: usize,
        /// Far ends of the handed out descriptors; EOF there means closed.
        peers: Vec<UnixStream>,
    }

    struct FakeLogin1 {
        state: Arc<Mutex<FakeState>>,
        signals: mpsc::UnboundedReceiver<bool>,
    }

    struct FakeHandle {
        state: Arc<Mutex<FakeState>>,
        signals: mpsc::UnboundedSender<bool>,
    }

    fn fake() -> (FakeLogin1, FakeHandle) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let (tx, rx) = mpsc::unbounded_channel();
        (
            FakeLogin1 {
                state: state.clone(),
                signals: rx,
            },
            FakeHandle { state, signals: tx },
        )
    }

    impl FakeHandle {
        fn signal(&self, going_to_sleep: bool) {
            self.signals.send(going_to_sleep).unwrap();
        }
        fn fail_next(&self, n: usize) {
            self.state.lock().unwrap().fail_next = n;
        }
        fn calls(&self) -> Vec<[String; 4]> {
            self.state.lock().unwrap().calls.clone()
        }
        /// Whether the descriptor handed out by the n-th successful call is closed.
        fn is_closed(&self, n: usize) -> bool {
            let state = self.state.lock().unwrap();
            let peer = &state.peers[n];
            peer.set_nonblocking(true).unwrap();
            matches!((&*peer).read(&mut [0u8; 1]), Ok(0))
        }
        fn handed_out(&self) -> usize {
            self.state.lock().unwrap().peers.len()
        }
    }

    impl Login1 for FakeLogin1 {
        async fn inhibit(
            &self,
            what: &str,
            who: &str,
            why: &str,
            mode: &str,
        ) -> Result<OwnedFd, PlatformError> {
            let mut state = self.state.lock().unwrap();
            state.calls.push([what, who, why, mode].map(str::to_owned));
            if state.fail_next > 0 {
                state.fail_next -= 1;
                return Err(PlatformError::Io("refused".into()));
            }
            let (near, far) = UnixStream::pair().unwrap();
            state.peers.push(far);
            Ok(near.into())
        }

        async fn next_prepare_for_sleep(&mut self) -> Option<bool> {
            self.signals.recv().await
        }
    }

    #[tokio::test]
    async fn going_to_sleep_then_release_then_resumed() {
        let (login, handle) = fake();
        let mut events = SleepCore::new(login).await.unwrap();
        assert_eq!(
            handle.calls(),
            vec![
                [
                    "sleep",
                    "AI Tuner",
                    "take back a candidate setting",
                    "delay"
                ]
                .map(str::to_owned)
            ]
        );
        assert!(!handle.is_closed(0));

        handle.signal(true);
        assert_eq!(events.next().await, Some(SleepEvent::GoingToSleep));
        assert!(
            !handle.is_closed(0),
            "lock is held until the consumer is ready"
        );
        events.ready_for_sleep();
        assert!(handle.is_closed(0));

        handle.signal(false);
        assert_eq!(events.next().await, Some(SleepEvent::Resumed));
        assert_eq!(handle.handed_out(), 2);
        assert!(!handle.is_closed(1));
        assert_eq!(handle.calls()[1], handle.calls()[0]);
    }

    #[tokio::test]
    async fn inhibit_failure_after_resume_is_retried() {
        let (login, handle) = fake();
        let mut events = SleepCore::new(login).await.unwrap();

        handle.signal(true);
        assert_eq!(events.next().await, Some(SleepEvent::GoingToSleep));
        events.ready_for_sleep();

        handle.fail_next(1);
        handle.signal(false);
        assert_eq!(events.next().await, Some(SleepEvent::Resumed));
        assert_eq!(handle.calls().len(), 2);
        assert_eq!(handle.handed_out(), 1, "second call failed");

        handle.signal(false);
        assert_eq!(events.next().await, Some(SleepEvent::Resumed));
        assert_eq!(handle.calls().len(), 3);
        assert_eq!(handle.handed_out(), 2);
        assert!(!handle.is_closed(1));
    }

    #[tokio::test]
    async fn awake_guard_released_on_drop() {
        let (login, handle) = fake();
        let guard = AwakeGuard::acquire_with(&login, "idle test").await.unwrap();
        assert!(!handle.is_closed(0));
        drop(guard);
        assert!(handle.is_closed(0));
    }

    #[tokio::test]
    async fn awake_guard_uses_block_mode_and_sleep_idle() {
        let (login, handle) = fake();
        let _guard = AwakeGuard::acquire_with(&login, "idle test").await.unwrap();
        assert_eq!(
            handle.calls(),
            vec![["sleep:idle", "AI Tuner", "idle test", "block"].map(str::to_owned)]
        );
    }

    fn listed_locks() -> String {
        let out = std::process::Command::new("systemd-inhibit")
            .args(["--list", "--no-pager"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn prepare_for_sleep_body_is_parsed() {
        for flag in [true, false] {
            let msg = zbus::Message::signal(PATH, IFACE, "PrepareForSleep")
                .unwrap()
                .build(&(flag,))
                .unwrap();
            assert_eq!(parse_prepare_for_sleep(&msg), Some(flag));
        }
        let bad = zbus::Message::signal(PATH, IFACE, "PrepareForSleep")
            .unwrap()
            .build(&("text",))
            .unwrap();
        assert_eq!(parse_prepare_for_sleep(&bad), None);
    }

    #[tokio::test]
    #[ignore = "uses the real system bus"]
    async fn real_logind_delay_inhibitor() {
        // Another running service may hold its own lock with the same text,
        // so only the change in the count is checked.
        let count = || {
            listed_locks()
                .lines()
                .filter(|l| l.contains("take back a candidate setting"))
                .count()
        };
        let before = count();
        let mut events = LogindSleepEvents::connect().await.unwrap();
        assert_eq!(count(), before + 1);
        events.ready_for_sleep();
        assert_eq!(count(), before);
    }

    #[tokio::test]
    #[ignore = "uses the real system bus"]
    async fn real_awake_guard() {
        assert!(!listed_locks().contains("AI Tuner lock test"));
        let guard = AwakeGuard::acquire("AI Tuner lock test").await.unwrap();
        assert!(listed_locks().contains("AI Tuner lock test"));
        drop(guard);
        assert!(!listed_locks().contains("AI Tuner lock test"));
    }
}
