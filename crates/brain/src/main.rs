//! `aituner-brain`: the user service that tunes the hardware.
//!
//! Loads the config, claims its data directory and socket, builds the executor
//! on the platform of this computer and runs it until SIGTERM or SIGINT. On a
//! signal a running trial is judged and its candidate taken off before the
//! process exits 0. A second signal, or the shutdown deadline, ends it without
//! that; then, and when the service ends by itself, it exits 1.
//!
//! Its loads run in children of it, which are this program with a hidden
//! argument.

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use aituner_brain::{
    BrainConfig, Claim, Env, ExecConfig, Executor, ExecutorParts, HistoryStore, HwdClient,
    IdleGate, LocalBench, PaceSetting, SHUTDOWN_DEADLINE, Service, SocketHwdClient, SystemClock,
    claim, platform_for, provider_source, run_service,
};
use aituner_schema::{BrainStatus, Stage};
use aituner_stress::ChildLoad;
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

/// The tuning service of AI Tuner. Runs as the user, never as root.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// Config file. Without it <config>/aituner/brain.toml is read, or the
    /// defaults are used if that file does not exist.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Runs the one load that is asked for on the standard input, as a child
    /// of the service.
    #[arg(long, hide = true, conflicts_with = "config")]
    run_load: bool,
}

/// This program as the child that runs a load. As a link it stays this
/// version, also when another one is installed while the service runs.
fn load_child() -> ChildLoad {
    ChildLoad {
        program: "/proc/self/exe".into(),
        args: vec!["--run-load".into()],
    }
}

/// Runs a load for the service, and opens nothing else.
fn run_load() -> ExitCode {
    // Who stops the service may tell every process of it at once. The service
    // ends the load then, and has to hear what it found until that time: the
    // child ends with its input, not with a signal. A handler stays for as
    // long as the process lives, also without its runtime.
    let handled = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .and_then(|runtime| {
            let _in = runtime.enter();
            let _ = signal(SignalKind::terminate())?;
            let _ = signal(SignalKind::interrupt())?;
            Ok(())
        });
    if let Err(e) = handled {
        eprintln!("cannot leave signals to the service: {e}");
    }
    // Not the name of the service, for who looks for that one by its name.
    let _ = std::fs::write("/proc/self/comm", "aituner-load");
    aituner_stress::child_main()
}

fn refuse_root(uid: u32) -> Result<(), &'static str> {
    if uid == 0 {
        return Err("aituner-brain must not run as root");
    }
    Ok(())
}

/// Runs `work` on a new runtime and does not wait for what it left behind. A
/// blocking call that hangs, such as a read of the journal, would otherwise
/// keep the process from ending.
fn run_to_end<T>(work: impl Future<Output = T>) -> std::io::Result<T> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(work);
    runtime.shutdown_background();
    Ok(result)
}

fn main() -> ExitCode {
    let args = Args::parse();
    if args.run_load {
        return run_load();
    }
    match run_to_end(run(args)).unwrap_or_else(|e| Err(e.to_string())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("aituner-brain: {e}");
            ExitCode::FAILURE
        }
    }
}

/// One message for every SIGTERM or SIGINT from now on.
fn signals() -> Result<mpsc::Receiver<()>, String> {
    let mut term = signal(SignalKind::terminate()).map_err(|e| format!("SIGTERM handler: {e}"))?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| format!("SIGINT handler: {e}"))?;
    let (tell, told) = mpsc::channel(2);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            if tell.send(()).await.is_err() {
                return;
            }
        }
    });
    Ok(told)
}

async fn run(args: Args) -> Result<(), String> {
    // The owner of this directory is the user the process runs as.
    let uid = std::fs::metadata("/proc/self")
        .map_err(|e| format!("cannot tell which user this is: {e}"))?
        .uid();
    refuse_root(uid)?;

    // Installed first, so that a signal that arrives during startup still
    // ends the service cleanly.
    let mut stops = signals()?;

    let env = Env::from_process();
    let cfg = BrainConfig::load(args.config.as_deref(), &env).map_err(|e| e.to_string())?;
    // Claimed before anything else: a second instance fails here, before it
    // can disturb the trial of the first.
    let Claim {
        lock,
        listener,
        socket,
    } = claim(
        &cfg.data_dir,
        &cfg.socket,
        &cfg.hwd_socket,
        env.runtime_dir.as_deref(),
    )?;
    // Never given up by this process: it ends with it.
    std::mem::forget(lock);
    let store = match HistoryStore::open_in(&cfg.data_dir) {
        Ok(store) => store,
        Err(e) => {
            socket.remove();
            return Err(e.to_string());
        }
    };

    let platform = tokio::select! {
        platform = platform_for(cfg.platform, Duration::from_secs(cfg.idle_threshold_s)) => platform,
        _ = stops.recv() => {
            socket.remove();
            return Ok(());
        }
    };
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
        consult_pace: Default::default(),
        trial_waits: false,
        awake_lock_missing: false,
        idle_test_possible: false,
        idle_test_for_trial: false,
        idle_test_after_return: false,
        limit_trials_stopped: false,
        missing_knobs: Vec::new(),
        limit_trial_wait: None,
        loads_held: None,
        history_trouble: None,
        trial_trouble: None,
        stopped_crash: None,
        language: ExecConfig::from(&cfg).language(),
        model_explain: None,
        kept_loads: None,
        kept_gain: None,
        gain_measurement: None,
        trial_minutes: None,
    });
    // Carries on with the saved session, unless the user had stopped.
    let executor = Executor::new(ExecutorParts {
        hwd: hwd.clone(),
        providers: provider_source(&cfg, platform.secrets),
        bench: Box::new(LocalBench::new(
            hwd.clone(),
            platform.kernel_log,
            load_child(),
        )),
        store,
        clock: Arc::new(SystemClock),
        gate,
        cfg: ExecConfig::from(&cfg),
        status,
        cores: platform.cores,
        pace: Arc::new(PaceSetting::open(&cfg.data_dir)),
        cpu_use: platform.cpu_use,
    });
    eprintln!("aituner-brain: listening on {}", cfg.socket.display());

    let service = Service {
        executor,
        hwd,
        heartbeat_interval: Duration::from_secs(cfg.heartbeat_interval_s),
        listener,
        socket,
        shutdown_deadline: SHUTDOWN_DEADLINE,
    };
    run_service(service, stops).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A journal read that hangs must not keep the process from ending.
    #[test]
    fn a_blocking_call_left_behind_does_not_delay_the_exit() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let began = std::time::Instant::now();
        run_to_end(async {
            let (running, started) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let _ = running.send(());
                let _ = held.recv_timeout(Duration::from_secs(8));
            });
            started.await.unwrap();
        })
        .unwrap();
        assert!(began.elapsed() < Duration::from_secs(4));
        drop(release);
    }

    #[test]
    fn a_load_is_run_by_this_program_with_an_argument_it_knows() {
        let child = load_child();
        let given = std::iter::once("aituner-brain".into()).chain(child.args);
        assert!(Args::try_parse_from(given).unwrap().run_load);
        // Here that is the program of these tests.
        let itself = std::process::Command::new(child.program)
            .arg("--list")
            .output()
            .unwrap();
        let listed = String::from_utf8(itself.stdout).unwrap();
        assert!(listed.contains("refuse_root_pure"), "{listed}");
    }

    #[test]
    fn refuse_root_pure() {
        assert_eq!(refuse_root(0), Err("aituner-brain must not run as root"));
        assert_eq!(refuse_root(1000), Ok(()));
    }
}
