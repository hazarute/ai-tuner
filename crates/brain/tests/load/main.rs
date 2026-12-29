//! The integration tests that run a load. It runs in a process, and starting
//! one would disturb the tests in `../it`.

mod bench;
mod child;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use aituner_ai::BoxFuture;
use aituner_brain::{ActivitySource, AwakeLock, SocketHwdClient};
use aituner_hw_sim::{SimConfig, build};
use aituner_hwd::config::HwdConfig;
use aituner_hwd::core::Hwd;
use aituner_hwd::server::{Shared, bind, serve};
use aituner_platform::{Activity, NoKernelLog, PlatformError};
use tokio::sync::{Mutex, watch};

/// A hardware daemon on simulated hardware, in this process.
struct Daemon {
    socket: PathBuf,
    core: Shared,
}

impl Daemon {
    /// Its socket and state live under `dir`. It ends with the runtime.
    fn start(dir: &Path) -> Self {
        let cfg = HwdConfig {
            socket_path: dir.join("hwd.sock"),
            state_dir: dir.join("state"),
            runtime_dir: dir.join("run"),
            ..HwdConfig::default()
        };
        let (modules, _) = build(&SimConfig::default());
        let core = Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).expect("hwd starts");
        let core: Shared = Arc::new(Mutex::new(core));
        let listener = bind(&cfg.socket_path, cfg.socket_mode).expect("socket binds");
        tokio::spawn(serve(listener, core.clone(), None, cfg.max_line_bytes));
        Self {
            socket: cfg.socket_path,
            core,
        }
    }

    fn client(&self) -> Arc<SocketHwdClient> {
        Arc::new(SocketHwdClient::new(&self.socket))
    }
}

/// A user who was away and may come back.
struct User(watch::Sender<Activity>);

impl User {
    fn away() -> Self {
        Self(watch::Sender::new(Activity::Idle { since_unix_ms: 1 }))
    }

    fn returns(&self) {
        self.0.send_replace(Activity::Active);
    }
}

impl ActivitySource for User {
    fn subscribe(&self) -> watch::Receiver<Activity> {
        self.0.subscribe()
    }
}

/// A computer that is never kept awake.
struct NoLock;

impl AwakeLock for NoLock {
    fn acquire<'a>(&'a self, _why: &'a str) -> BoxFuture<'a, Result<Box<dyn Send>, PlatformError>> {
        Box::pin(async { Ok(Box::new(()) as Box<dyn Send>) })
    }
}
