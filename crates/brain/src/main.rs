//! `aituner-brain`: the user service that tunes the hardware.
//!
//! Loads the config, opens its socket, builds the executor on the platform of
//! this computer and runs it until SIGTERM or SIGINT. On a signal a running
//! trial is judged and its candidate taken off before the process exits 0. If
//! the service ends by itself it exits 1.

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use aituner_brain::{
    BrainConfig, Env, ExecConfig, Executor, ExecutorParts, HistoryStore, HwdClient, IdleGate,
    LocalBench, Service, SocketHwdClient, SystemClock, bind, platform_for, provider_source,
    run_service,
};
use aituner_schema::{BrainStatus, Stage};
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

/// The tuning service of AI Tuner. Runs as the user, never as root.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// Config file. Without it <config>/aituner/brain.toml is read, or the
    /// defaults are used if that file does not exist.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

fn refuse_root(uid: u32) -> Result<(), &'static str> {
    if uid == 0 {
        return Err("aituner-brain must not run as root");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("aituner-brain: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), String> {
    // The owner of this directory is the user the process runs as.
    let uid = std::fs::metadata("/proc/self")
        .map_err(|e| format!("cannot tell which user this is: {e}"))?
        .uid();
    refuse_root(uid)?;

    // Installed first, so that a signal that arrives during startup still
    // ends the service cleanly.
    let mut term = signal(SignalKind::terminate()).map_err(|e| format!("SIGTERM handler: {e}"))?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| format!("SIGINT handler: {e}"))?;

    let cfg = BrainConfig::load(args.config.as_deref(), &Env::from_process())
        .map_err(|e| e.to_string())?;
    // Bound before anything else: a second instance fails here, before it
    // can disturb the trial of the first.
    let listener = bind(&cfg.socket)
        .map_err(|e| format!("cannot open socket {}: {e}", cfg.socket.display()))?;
    let store = match HistoryStore::open_in(&cfg.data_dir) {
        Ok(store) => store,
        Err(e) => {
            let _ = std::fs::remove_file(&cfg.socket);
            return Err(e.to_string());
        }
    };

    let platform = platform_for(cfg.platform, Duration::from_secs(cfg.idle_threshold_s)).await;
    let hwd: Arc<dyn HwdClient> = Arc::new(SocketHwdClient::new(&cfg.hwd_socket));
    let gate = platform
        .activity
        .zip(platform.awake)
        .map(|(activity, awake)| IdleGate::new(activity, awake));
    let (status, _) = watch::channel(BrainStatus {
        stage: Stage::Stopped,
        goal: None,
        test_mode: None,
        phase_id: None,
        last_explain: None,
        month_cost_usd: 0.0,
        cost_unknown_calls: 0,
        calls_today: 0,
        waiting: None,
    });
    // Carries on with the saved session, unless the user had stopped.
    let executor = Executor::new(ExecutorParts {
        hwd: hwd.clone(),
        providers: provider_source(&cfg, platform.secrets),
        bench: Box::new(LocalBench::new(hwd.clone(), platform.kernel_log)),
        store,
        clock: Arc::new(SystemClock),
        gate,
        cfg: ExecConfig::from(&cfg),
        status,
        cores: platform.cores,
    });
    eprintln!("aituner-brain: listening on {}", cfg.socket.display());

    let service = Service {
        executor,
        hwd,
        heartbeat_interval: Duration::from_secs(cfg.heartbeat_interval_s),
        listener,
        socket: cfg.socket,
    };
    run_service(service, async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuse_root_pure() {
        assert_eq!(refuse_root(0), Err("aituner-brain must not run as root"));
        assert_eq!(refuse_root(1000), Ok(()));
    }
}
