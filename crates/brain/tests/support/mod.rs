//! A hardware daemon on simulated hardware, run inside the test process.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aituner_hw_sim::{SimConfig, SimHandle, build};
use aituner_hwd::config::HwdConfig;
use aituner_hwd::core::Hwd;
use aituner_hwd::server::{Shared, bind, run_watchdog, serve};
use aituner_platform::NoKernelLog;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Upper bound for the old daemon's connections to end.
const RELEASE_WAIT: Duration = Duration::from_secs(10);

pub struct SimHwdOptions {
    pub sim: SimConfig,
    pub heartbeat_timeout_s: u64,
    pub thermal_poll_s: u64,
}

impl Default for SimHwdOptions {
    fn default() -> Self {
        Self {
            sim: SimConfig::default(),
            heartbeat_timeout_s: 90,
            thermal_poll_s: 1,
        }
    }
}

/// A running daemon: where it listens, its simulated hardware and its core.
pub struct SimHwd {
    pub socket: PathBuf,
    pub sim: SimHandle,
    pub hwd: Shared,
    tasks: Vec<JoinHandle<()>>,
}

/// Starts a daemon whose socket and state live under `dir`.
pub async fn start_sim_hwd(dir: &Path, opts: SimHwdOptions) -> SimHwd {
    let cfg = HwdConfig {
        socket_path: dir.join("hwd.sock"),
        state_dir: dir.join("state"),
        heartbeat_timeout_s: opts.heartbeat_timeout_s,
        thermal_poll_s: opts.thermal_poll_s,
        ..HwdConfig::default()
    };
    let (modules, sim) = build(&opts.sim);
    let hwd = Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).expect("hwd starts");
    let hwd: Shared = Arc::new(Mutex::new(hwd));
    let listener = bind(&cfg.socket_path, cfg.socket_mode).expect("socket binds");

    let server = serve(listener, hwd.clone(), None, cfg.max_line_bytes);
    let watchdog = run_watchdog(hwd.clone(), Duration::from_secs(cfg.thermal_poll_s));
    let tasks = vec![
        tokio::spawn(async move {
            server.await.expect("the server runs");
        }),
        tokio::spawn(watchdog),
    ];
    SimHwd {
        socket: cfg.socket_path,
        sim,
        hwd,
        tasks,
    }
}

/// Kills `old` without a clean shutdown and starts a daemon on new simulated
/// hardware with the same state directory, as after a crash.
pub async fn restart_sim_hwd(old: SimHwd, dir: &Path, opts: SimHwdOptions) -> SimHwd {
    for task in &old.tasks {
        task.abort();
    }
    for task in old.tasks {
        let ended = task.await;
        assert!(
            ended.is_err_and(|e| e.is_cancelled()),
            "a daemon task ended by itself"
        );
    }
    // Connection tasks hold the core until their client has hung up.
    let released = async {
        while Arc::strong_count(&old.hwd) > 1 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(RELEASE_WAIT, released)
        .await
        .expect("the old core is released");
    drop(old.hwd);
    start_sim_hwd(dir, opts).await
}
