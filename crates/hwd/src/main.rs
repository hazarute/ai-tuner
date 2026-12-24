//! `aituner-hwd`: the hardware daemon process.
//!
//! Loads the config, opens the control socket, starts the core on the
//! configured hardware, then serves clients and runs the thermal watchdog
//! until SIGTERM or SIGINT. On a signal it shuts the core down, removes the
//! socket and exits 0. If the server or the thermal watchdog stops on its
//! own, it does the same and exits 1. If the sleep notifications stop, it
//! only logs that.

use std::convert::Infallible;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aituner_hwd::config::HwdConfig;
use aituner_hwd::core::Hwd;
use aituner_hwd::platform_registry::platform_for;
use aituner_hwd::registry;
use aituner_hwd::server::{Shared, bind, run_reapply, run_sleep_guard, run_watchdog, serve};
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinError;

/// Hardware daemon of AI Tuner.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// Config file. Without it /etc/aituner/hwd.toml is read, or the
    /// defaults are used if that file does not exist.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    // `run` only returns when the daemon could not start.
    let Err(e) = run(args).await;
    eprintln!("aituner-hwd: {e}");
    ExitCode::FAILURE
}

/// Runs the daemon. Once it has started, it ends the process itself and
/// does not return.
async fn run(args: Args) -> Result<Infallible, String> {
    // Installed first, so a signal that arrives during startup is not
    // handled by the default action, which would skip the clean shutdown.
    let mut term = signal(SignalKind::terminate()).map_err(|e| format!("SIGTERM handler: {e}"))?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| format!("SIGINT handler: {e}"))?;

    let cfg = HwdConfig::load(args.config.as_deref()).map_err(|e| e.to_string())?;

    // The socket is bound before the core starts: a second instance fails
    // here, before it touches the state directory or the hardware.
    let listener = bind(&cfg.socket_path, cfg.socket_mode)
        .map_err(|e| format!("cannot open socket {}: {e}", cfg.socket_path.display()))?;

    let cores = if matches!(cfg.hardware, aituner_hwd::config::HardwareSelect::Auto) {
        aituner_hwd::platform_registry::cpu_cores(&cfg.hardware_root)
    } else {
        Err("topology not needed".into())
    };
    let (modules, _sim) = registry::modules_for(
        &cfg.hardware,
        &cfg.hardware_root,
        cores,
        registry::selected_verified(&cfg),
    );
    let platform = platform_for(cfg.platform, &cfg.state_dir, cfg.watchdog_timeout_s).await;
    // Before the core starts and before any client is served: a last-known-good
    // value written at startup that freezes the computer is then caught by the
    // watchdog, and no client request can race with this call.
    if let Some(hw_watchdog) = &platform.watchdog
        && let Err(e) = hw_watchdog.apply_at_start()
    {
        eprintln!("aituner-hwd: cannot restore the hardware watchdog setting: {e}");
    }
    let hwd = match Hwd::start(&cfg, modules, &*platform.kernel_log, Instant::now()) {
        Ok(hwd) => hwd,
        Err(e) => {
            remove_socket(&cfg.socket_path);
            return Err(e.to_string());
        }
    };
    let status = hwd.status();
    eprintln!(
        "aituner-hwd: listening on {} (hardware {}, monitor-only {})",
        cfg.socket_path.display(),
        status.hardware_id,
        status.monitor_only
    );

    let boot_reapply_pending = hwd.reapply_pending();
    let shared: Shared = Arc::new(tokio::sync::Mutex::new(hwd));
    let mut server = tokio::spawn(serve(
        listener,
        shared.clone(),
        platform.watchdog.clone(),
        cfg.max_line_bytes,
    ));
    let mut watchdog = tokio::spawn(run_watchdog(
        shared.clone(),
        Duration::from_secs(cfg.thermal_poll_s),
    ));
    let boot_reapply = boot_reapply_pending.then(|| {
        tokio::spawn(run_reapply(
            shared.clone(),
            cfg.resume_retry_delays_s.clone(),
        ))
    });

    // Started only now: `Hwd::start` has finished its blocking work. Unlike
    // the tasks above, its end does not stop the daemon, which then runs
    // without sleep protection.
    let sleep_guard = platform.sleep.map(|events| {
        tokio::spawn(run_sleep_guard(
            shared.clone(),
            events,
            cfg.resume_retry_delays_s.clone(),
        ))
    });

    let failure = tokio::select! {
        _ = term.recv() => None,
        _ = int.recv() => None,
        r = &mut server => Some(task_ended("server", r.map(|r| r.err()))),
        r = &mut watchdog => Some(task_ended("thermal watchdog", r.map(|()| None))),
    };
    // No new client is accepted from here on. Requests that queued for the
    // core before the lock below may still run first (the lock is fair), so
    // a candidate may be applied just before shutdown; shutdown() takes any
    // active candidate back. Requests that queue after it stay blocked until
    // the process exits.
    server.abort();
    watchdog.abort();
    if let Some(boot_reapply) = &boot_reapply {
        boot_reapply.abort();
    }
    if let Some(sleep_guard) = &sleep_guard {
        sleep_guard.abort();
    }
    let mut core = shared.lock().await;
    match failure {
        None => core.shutdown(),
        Some(_) => core.shutdown_after_failure(),
    }
    remove_socket(&cfg.socket_path);
    let code = match failure {
        None => 0,
        Some(message) => {
            eprintln!("aituner-hwd: {message}");
            1
        }
    };
    // Exiting with the lock still held: nothing can reach the core after
    // the clean-shutdown marker is written.
    std::process::exit(code);
}

/// Describes how a task that should run forever came to an end.
fn task_ended(name: &str, result: Result<Option<io::Error>, JoinError>) -> String {
    match result {
        Ok(Some(e)) => format!("{name} stopped with an error: {e}"),
        Ok(None) => format!("{name} stopped unexpectedly"),
        Err(e) if e.is_panic() => format!("{name} panicked"),
        Err(e) => format!("{name} was cancelled: {e}"),
    }
}

fn remove_socket(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("aituner-hwd: cannot remove {}: {e}", path.display()),
    }
}
