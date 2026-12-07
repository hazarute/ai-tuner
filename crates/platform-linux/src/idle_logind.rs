//! logind idle hint of the user's display session, polled periodically.

use std::time::Duration;

use tokio::task::JoinHandle;
use zbus::proxy::{Builder, CacheProperties};
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy};

use crate::idle::{Publisher, SourceState};

const DEST: &str = "org.freedesktop.login1";
const USER_PATH: &str = "/org/freedesktop/login1/user/self";
const USER_IFACE: &str = "org.freedesktop.login1.User";
const SESSION_IFACE: &str = "org.freedesktop.login1.Session";
const MAX_POLL: Duration = Duration::from_secs(5);

pub(crate) struct LogindSource {
    task: JoinHandle<()>,
}

impl Drop for LogindSource {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LogindSource {
    /// `None` when the system bus or the session is unavailable.
    pub(crate) async fn start(threshold: Duration, publisher: Publisher) -> Option<LogindSource> {
        let session = Session::open().await?;
        let first = session.read().await?;
        publisher.set_logind(Some(first));
        let interval = (threshold / 2).min(MAX_POLL);
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                publisher.set_logind(session.read().await);
            }
        });
        Some(LogindSource { task })
    }
}

/// Proxy without property caching, so every read is a real D-Bus Get.
async fn uncached(conn: &Connection, path: &str, iface: &'static str) -> Option<Proxy<'static>> {
    Builder::new(conn)
        .destination(DEST)
        .ok()?
        .path(path.to_owned())
        .ok()?
        .interface(iface)
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()
}

struct Session {
    proxy: Proxy<'static>,
}

impl Session {
    async fn open() -> Option<Session> {
        let conn = Connection::system().await.ok()?;
        let user = uncached(&conn, USER_PATH, USER_IFACE).await?;
        let (_id, path): (String, OwnedObjectPath) = user.get_property("Display").await.ok()?;
        let proxy = uncached(&conn, path.as_str(), SESSION_IFACE).await?;
        Some(Session { proxy })
    }

    async fn read(&self) -> Option<SourceState> {
        let idle: bool = self.proxy.get_property("IdleHint").await.ok()?;
        if !idle {
            return Some(SourceState::Active);
        }
        let since_us: u64 = self.proxy.get_property("IdleSinceHint").await.ok()?;
        Some(SourceState::Idle {
            since_unix_ms: since_us / 1000,
        })
    }
}
