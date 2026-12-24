//! Local control socket of hwd.
//!
//! Clients send one JSON request envelope per line and get one response
//! envelope per line back. Each connection runs in its own task; the core
//! is locked only while a single request is handled, never while reading
//! from or writing to a client.

use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aituner_platform::{SleepEvent, SleepEvents, WatchdogControl};
use aituner_schema::{
    ApiError, IPC_VERSION, Request, RequestEnvelope, Response, ResponseBody, ResponseEnvelope,
    RevertReason,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

use crate::core::{Hwd, ReapplyOutcome};

/// The core shared between connection tasks and the watchdog.
pub type Shared = Arc<Mutex<Hwd>>;

/// How long a connection closed for an oversized line keeps discarding
/// the client's remaining input, so the client reads the error and a clean
/// end of stream rather than a reset.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Pause after a failed `accept`, so a persistent error (such as running
/// out of file descriptors) does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Answers one request on the core. Requests that change state answer
/// `Done` on success; times are taken from the clock at the call.
pub fn handle(hwd: &mut Hwd, req: Request) -> Result<Response, ApiError> {
    Ok(match req {
        Request::Hello => Response::Hello {
            version: IPC_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").into(),
        },
        Request::GetStatus => Response::Status(hwd.status()),
        Request::ListKnobs => Response::Knobs { knobs: hwd.knobs() },
        Request::ReadTelemetry => Response::Telemetry {
            samples: hwd.telemetry(),
        },
        Request::SetGoal { goal } => {
            hwd.set_goal(goal)?;
            Response::Done
        }
        Request::SetGoalIfNoCandidate { goal } => {
            if hwd.candidate.is_some() {
                return Err(ApiError::StateChanged);
            }
            hwd.set_goal(goal)?;
            Response::Done
        }
        Request::SetGoalIfResetUnchanged {
            goal,
            factory_reset_id,
        } => {
            // A candidate does not stand in the way: `set_goal` lowers what
            // the new goal does not allow in it too.
            if hwd.factory_reset_id != factory_reset_id {
                return Err(ApiError::StateChanged);
            }
            hwd.set_goal(goal)?;
            Response::Done
        }
        Request::ApplyCandidate { changes } => {
            hwd.apply_candidate(&changes, Instant::now())?;
            Response::Done
        }
        Request::ApplyCandidateIfUnchanged { changes, expected } => {
            if hwd
                .knobs()
                .iter()
                .map(aituner_schema::knob::GuardKnob::from)
                .collect::<Vec<_>>()
                != expected
            {
                return Err(ApiError::StateChanged);
            }
            hwd.apply_candidate(&changes, Instant::now())?;
            Response::Done
        }
        Request::ReserveCandidate => {
            if hwd.candidate.is_some() {
                return Err(ApiError::StateChanged);
            }
            let candidate_id = crate::core::operation_id();
            hwd.reserved_candidate_id = Some(candidate_id.clone());
            Response::CandidateReserved { candidate_id }
        }
        Request::ApplyOwnedCandidateIfUnchanged {
            candidate_id,
            changes,
            expected,
        } => {
            if hwd.reserved_candidate_id.as_deref() != Some(&candidate_id) {
                return Err(ApiError::StateChanged);
            }
            hwd.reserved_candidate_id = None;
            if hwd
                .knobs()
                .iter()
                .map(aituner_schema::knob::GuardKnob::from)
                .collect::<Vec<_>>()
                != expected
                || hwd.candidate.is_some()
            {
                return Err(ApiError::StateChanged);
            }
            hwd.apply_candidate_with_owner(&changes, Instant::now(), Some(candidate_id))?;
            Response::Done
        }
        Request::PromoteOwnedCandidate { candidate_id } => {
            check_candidate_owner(hwd, &candidate_id)?;
            hwd.promote_candidate(Instant::now())?;
            Response::Done
        }
        Request::RevertOwnedCandidate { candidate_id } => {
            if hwd.reserved_candidate_id.as_deref() == Some(&candidate_id) {
                // Invalidate even if a delayed apply has not reached the lock.
                hwd.reserved_candidate_id = None;
            } else {
                check_candidate_owner(hwd, &candidate_id)?;
                hwd.revert_to_lkg(RevertReason::Requested)?;
            }
            Response::Done
        }
        Request::MarkOwnedCandidateFailed { candidate_id, note } => {
            if hwd.reserved_candidate_id.as_deref() == Some(&candidate_id) {
                hwd.reserved_candidate_id = None;
            } else {
                check_candidate_owner(hwd, &candidate_id)?;
                hwd.mark_candidate_failed(note)?;
            }
            Response::Done
        }
        Request::PromoteCandidate => {
            hwd.promote_candidate(Instant::now())?;
            Response::Done
        }
        Request::RevertToLkg => {
            hwd.revert_to_lkg(RevertReason::Requested)?;
            Response::Done
        }
        Request::MarkCandidateFailed { note } => {
            hwd.mark_candidate_failed(note)?;
            Response::Done
        }
        Request::FactoryReset => {
            hwd.factory_reset()?;
            Response::Done
        }
        Request::AcknowledgeGuard => {
            hwd.acknowledge_guard()?;
            Response::Done
        }
        Request::Heartbeat => {
            hwd.heartbeat(Instant::now());
            Response::Done
        }
        Request::GetEvents { since_seq } => Response::Events {
            events: hwd.events_since(since_seq),
        },
        Request::GetWatchdog | Request::SetWatchdog { .. } => {
            return Err(watchdog_unavailable());
        }
        Request::AcceptRisk { text_version } => {
            hwd.accept_risk(text_version, Instant::now())?;
            Response::Done
        }
    })
}

fn check_candidate_owner(hwd: &Hwd, candidate_id: &str) -> Result<(), ApiError> {
    if hwd.candidate.is_some() && hwd.candidate_id.as_deref() == Some(candidate_id) {
        Ok(())
    } else {
        Err(ApiError::StateChanged)
    }
}

/// Creates the socket at `path` with permission bits `mode`. A missing
/// parent directory is created and a socket file left behind by an earlier
/// run (one that refuses connections) is removed. A socket another instance
/// is listening on fails with `AddrInUse`; anything else already at `path`
/// fails too. In both cases the file is left alone. Must run inside a tokio runtime.
pub fn bind(path: &Path, mode: u32) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            // Only a socket nobody listens on is left over; a live one
            // belongs to another running instance.
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!(
                            "another aituner-hwd is already listening on {}",
                            path.display()
                        ),
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

/// Accepts connections forever, each in its own task. A failing or
/// panicking connection affects only itself.
///
/// `hw_watchdog` answers the hardware-watchdog requests; without it they fail
/// with a platform error.
pub async fn serve(
    listener: UnixListener,
    hwd: Shared,
    hw_watchdog: Option<Arc<dyn WatchdogControl>>,
    max_line_bytes: usize,
) -> io::Result<()> {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let hwd = hwd.clone();
                let hw_watchdog = hw_watchdog.clone();
                tokio::spawn(async move {
                    if let Err(e) = connection(stream, hwd, hw_watchdog, max_line_bytes).await {
                        eprintln!("hwd: connection ended with error: {e}");
                    }
                });
            }
            Err(e) => {
                eprintln!("hwd: accept failed: {e}");
                tokio::time::sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

/// Runs the watchdog of the core every `poll`, forever.
pub async fn run_watchdog(hwd: Shared, poll: Duration) {
    let mut interval = tokio::time::interval(poll);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        hwd.lock().await.tick(Instant::now());
    }
}

/// Retries [`Hwd::reapply`] at the configured delays in seconds while
/// `reapply_pending` remains set for the same generation and the system is not
/// asleep.
pub async fn run_reapply(hwd: Shared, delays: Vec<u64>) {
    let (generation, pending, sleeping) = {
        let core = hwd.lock().await;
        (core.reapply_gen(), core.reapply_pending(), core.sleeping())
    };
    if !pending || sleeping {
        return;
    }
    for (i, secs) in delays.iter().enumerate() {
        tokio::time::sleep(Duration::from_secs(*secs)).await;
        let last_try = i + 1 == delays.len();
        let mut core = hwd.lock().await;
        if core.reapply_gen() != generation || !core.reapply_pending() || core.sleeping() {
            break;
        }
        if core.reapply(Instant::now(), last_try) == ReapplyOutcome::Done {
            break;
        }
    }
}

/// Aborts an active `run_reapply` task if `run_sleep_guard` is cancelled or a
/// newer sleep/resume transition supersedes it. Disarmed on normal stream EOF
/// so a finite retry loop can finish restoring LKG.
struct ReapplyGuard(Option<tokio::task::JoinHandle<()>>);

impl ReapplyGuard {
    fn new() -> Self {
        Self(None)
    }

    fn abort(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }

    fn replace(&mut self, task: tokio::task::JoinHandle<()>) {
        self.abort();
        self.0 = Some(task);
    }

    fn detach(&mut self) {
        self.0 = None;
    }
}

impl Drop for ReapplyGuard {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Follows the sleep notifications of the platform until they end.
///
/// Before the computer sleeps the candidate is taken back and candidates are
/// refused; the platform is told only after the core is unlocked again. After
/// waking, the core puts its values on the hardware again, spawning
/// [`run_reapply`] if the device is temporarily not ready. When the
/// notifications end, candidates are accepted again and the function returns
/// without aborting any active retry task; the daemon keeps running without
/// sleep protection.
///
/// `next` is awaited directly and never raced against anything: a dropped
/// call can lose the wake-up. Stop the loop by aborting its whole task.
pub async fn run_sleep_guard(
    hwd: Shared,
    mut events: Box<dyn SleepEvents>,
    retry_delays_s: Vec<u64>,
) {
    let mut reapply_task = ReapplyGuard::new();
    while let Some(event) = events.next().await {
        match event {
            SleepEvent::GoingToSleep => {
                reapply_task.abort();
                hwd.lock().await.prepare_for_sleep();
                events.ready_for_sleep();
            }
            SleepEvent::Resumed => {
                reapply_task.abort();
                let outcome = hwd.lock().await.resume_after_sleep(Instant::now());
                if outcome == ReapplyOutcome::RetryLater {
                    reapply_task.replace(tokio::spawn(run_reapply(
                        hwd.clone(),
                        retry_delays_s.clone(),
                    )));
                }
            }
        }
    }
    reapply_task.detach();
    eprintln!("hwd: sleep notifications ended; running without sleep protection");
    hwd.lock().await.clear_sleeping();
}

/// Serves one client until it closes the connection or sends a line longer
/// than `max_line_bytes`. A final line without a newline is still answered.
async fn connection(
    stream: UnixStream,
    hwd: Shared,
    hw_watchdog: Option<Arc<dyn WatchdogControl>>,
    max_line_bytes: usize,
) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    // One byte over the limit is read, so a line that is too long can be
    // told apart from one that is exactly at the limit.
    let limit = u64::try_from(max_line_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    loop {
        buf.clear();
        let n = (&mut reader)
            .take(limit)
            .read_until(b'\n', &mut buf)
            .await?;
        if n == 0 {
            return Ok(());
        }
        let line = match buf.strip_suffix(b"\n") {
            Some(line) => line,
            None if buf.len() > max_line_bytes => {
                let reply = envelope(
                    None,
                    Err(ApiError::LineTooLong {
                        max_bytes: max_line_bytes,
                    }),
                );
                send(&mut write, &reply).await?;
                write.shutdown().await?;
                drain(&mut reader).await;
                return Ok(());
            }
            // End of stream after a line without a newline.
            None => &buf[..],
        };
        let reply = answer(&hwd, hw_watchdog.as_ref(), line).await;
        send(&mut write, &reply).await?;
    }
}

/// Turns one request line into its response. The core is locked only for
/// a request that parsed, and only while it is handled. The hardware-watchdog
/// requests never take the core lock: they can run commands that take long.
async fn answer(
    hwd: &Shared,
    hw_watchdog: Option<&Arc<dyn WatchdogControl>>,
    line: &[u8],
) -> ResponseEnvelope {
    let value: serde_json::Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(e) => return envelope(None, Err(malformed(e))),
    };
    let id = value.get("id").and_then(serde_json::Value::as_u64);
    // Checked before the request is decoded: another protocol version may
    // carry requests this one does not know.
    if let Some(v) = value.get("v").and_then(serde_json::Value::as_u64)
        && v != u64::from(IPC_VERSION)
    {
        return envelope(
            id,
            Err(ApiError::VersionMismatch {
                expected: IPC_VERSION,
            }),
        );
    }
    let request: RequestEnvelope = match serde_json::from_value(value) {
        Ok(r) => r,
        Err(e) => return envelope(id, Err(malformed(e))),
    };
    // Checked again on the decoded envelope: it may also arrive in array
    // form, which the check above does not see.
    if request.v != IPC_VERSION {
        return envelope(
            Some(request.id),
            Err(ApiError::VersionMismatch {
                expected: IPC_VERSION,
            }),
        );
    }
    let result = match request.req {
        req @ (Request::GetWatchdog | Request::SetWatchdog { .. }) => {
            watchdog_request(hw_watchdog, req).await
        }
        Request::AcceptRisk { text_version } => {
            let mut core = hwd.lock().await;
            match core.accept_risk(text_version, Instant::now()) {
                Ok(ReapplyOutcome::Done) => Ok(Response::Done),
                Ok(ReapplyOutcome::RetryLater) => {
                    let delays = core.config().resume_retry_delays_s.clone();
                    if delays.is_empty() {
                        let _ = core.reapply(Instant::now(), true);
                    } else {
                        drop(core);
                        tokio::spawn(run_reapply(Arc::clone(hwd), delays));
                    }
                    Ok(Response::Done)
                }
                Err(e) => Err(e),
            }
        }
        req => {
            let mut core = hwd.lock().await;
            handle(&mut core, req)
        }
    };
    envelope(Some(request.id), result)
}

/// Runs a hardware-watchdog request on a blocking thread, outside the core.
async fn watchdog_request(
    hw_watchdog: Option<&Arc<dyn WatchdogControl>>,
    req: Request,
) -> Result<Response, ApiError> {
    let Some(control) = hw_watchdog else {
        return Err(watchdog_unavailable());
    };
    let control = Arc::clone(control);
    let outcome = tokio::task::spawn_blocking(move || match req {
        Request::SetWatchdog { enabled } => control.set_enabled(enabled),
        _ => control.status(),
    })
    .await;
    match outcome {
        Ok(Ok(status)) => Ok(Response::Watchdog(status)),
        Ok(Err(e)) => Err(ApiError::Platform {
            message: e.to_string(),
        }),
        Err(e) => Err(ApiError::Platform {
            message: format!("watchdog task failed: {e}"),
        }),
    }
}

fn watchdog_unavailable() -> ApiError {
    ApiError::Platform {
        message: "watchdog control is not available".into(),
    }
}

fn malformed(e: serde_json::Error) -> ApiError {
    ApiError::Malformed {
        message: e.to_string(),
    }
}

fn envelope(id: Option<u64>, result: Result<Response, ApiError>) -> ResponseEnvelope {
    ResponseEnvelope {
        v: IPC_VERSION,
        id,
        result: match result {
            Ok(r) => ResponseBody::Ok(r),
            Err(e) => ResponseBody::Err(e),
        },
    }
}

async fn send(write: &mut OwnedWriteHalf, reply: &ResponseEnvelope) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(reply).map_err(io::Error::other)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await
}

/// Discards what the client still sends, until it closes or
/// [`DRAIN_TIMEOUT`] passes. Closing a Unix socket with unread input makes
/// the peer's next read fail instead of seeing end of stream.
async fn drain<R: AsyncRead + Unpin>(reader: &mut R) {
    let mut scratch = [0u8; 4096];
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while matches!(reader.read(&mut scratch).await, Ok(n) if n > 0) {}
    })
    .await;
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::{Future, ready};
    use std::pin::Pin;

    use aituner_hw_sim::{SimConfig, SimHandle, build};
    use aituner_schema::{Goal, KnobChange, KnobId};
    use tempfile::TempDir;

    use super::*;
    use crate::config::HwdConfig;
    use crate::store::Store;

    const C3: &str = "cpu.co.core3";
    const C4: &str = "cpu.co.core4";

    fn k(s: &str) -> KnobId {
        s.parse().unwrap()
    }

    fn change(knob: &str, value: i32) -> KnobChange {
        KnobChange {
            knob: k(knob),
            value,
        }
    }

    #[test]
    fn owned_operations_refuse_a_candidate_changed_by_hand() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, _) = build(&SimConfig::default());
        let cfg = HwdConfig {
            state_dir: dir.path().join("state"),
            ..HwdConfig::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        let mut h = Hwd::for_test(modules, store, cfg);
        h.set_goal(Goal::CoolPerformance).unwrap();
        let expected = h
            .knobs()
            .iter()
            .map(aituner_schema::knob::GuardKnob::from)
            .collect();
        let Response::CandidateReserved { candidate_id } =
            handle(&mut h, Request::ReserveCandidate).unwrap()
        else {
            panic!("expected candidate id")
        };
        handle(
            &mut h,
            Request::ApplyOwnedCandidateIfUnchanged {
                candidate_id: candidate_id.clone(),
                changes: vec![change(C3, -5)],
                expected,
            },
        )
        .unwrap();
        h.apply_candidate(&[change(C4, -5)], Instant::now())
            .unwrap();
        assert_eq!(
            handle(
                &mut h,
                Request::PromoteOwnedCandidate {
                    candidate_id: candidate_id.clone()
                }
            ),
            Err(ApiError::StateChanged)
        );
        assert_eq!(
            handle(
                &mut h,
                Request::RevertOwnedCandidate {
                    candidate_id: candidate_id.clone()
                }
            ),
            Err(ApiError::StateChanged)
        );
        assert_eq!(
            handle(
                &mut h,
                Request::MarkOwnedCandidateFailed {
                    candidate_id,
                    note: "test".into()
                }
            ),
            Err(ApiError::StateChanged)
        );
        assert!(h.status().candidate_active);
        assert!(
            h.knobs()
                .iter()
                .any(|state| state.spec.id == k(C4) && state.current == -5 && state.lkg == 0)
        );
    }

    #[test]
    fn owned_operations_refuse_an_identical_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, _) = build(&SimConfig::default());
        let cfg = HwdConfig {
            state_dir: dir.path().join("state"),
            ..HwdConfig::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        let mut h = Hwd::for_test(modules, store, cfg);
        h.set_goal(Goal::CoolPerformance).unwrap();
        let expected = h
            .knobs()
            .iter()
            .map(aituner_schema::knob::GuardKnob::from)
            .collect();
        let Response::CandidateReserved { candidate_id } =
            handle(&mut h, Request::ReserveCandidate).unwrap()
        else {
            panic!("expected candidate id")
        };
        handle(
            &mut h,
            Request::ApplyOwnedCandidateIfUnchanged {
                candidate_id: candidate_id.clone(),
                changes: vec![change(C3, -5)],
                expected,
            },
        )
        .unwrap();
        h.revert_to_lkg(RevertReason::Requested).unwrap();
        h.apply_candidate(&[change(C3, -5)], Instant::now())
            .unwrap();
        assert_eq!(
            handle(&mut h, Request::PromoteOwnedCandidate { candidate_id }),
            Err(ApiError::StateChanged)
        );
        assert!(h.status().candidate_active);
        assert!(
            h.knobs()
                .iter()
                .any(|state| state.spec.id == k(C3) && state.current == -5 && state.lkg == 0)
        );
    }

    /// What the core and the hardware looked like at one moment.
    #[derive(Debug, PartialEq)]
    struct Seen {
        lock_free: bool,
        sleeping: bool,
        candidate: bool,
        core3: i32,
        core4: i32,
    }

    /// A scripted event stream that looks at the core whenever it is asked
    /// for an event or told that sleep may start.
    struct Script {
        events: VecDeque<(Option<SleepEvent>, bool)>,
        hwd: Shared,
        sim: SimHandle,
        seen: Arc<std::sync::Mutex<Vec<Seen>>>,
        ready: Arc<std::sync::Mutex<Vec<Seen>>>,
    }

    impl Script {
        fn look(&self) -> Seen {
            let core3 = self.sim.value(&k(C3));
            let core4 = self.sim.value(&k(C4));
            match self.hwd.try_lock() {
                Ok(h) => Seen {
                    lock_free: true,
                    sleeping: h.sleeping,
                    candidate: h.candidate.is_some(),
                    core3,
                    core4,
                },
                Err(_) => Seen {
                    lock_free: false,
                    sleeping: false,
                    candidate: false,
                    core3,
                    core4,
                },
            }
        }
    }

    impl SleepEvents for Script {
        fn next(&mut self) -> Pin<Box<dyn Future<Output = Option<SleepEvent>> + Send + '_>> {
            let seen = self.look();
            self.seen.lock().unwrap().push(seen);
            let (event, hardware_forgets) = self.events.pop_front().unwrap_or((None, false));
            if hardware_forgets {
                self.sim.reset_to_factory();
            }
            Box::pin(ready(event))
        }

        fn ready_for_sleep(&mut self) {
            let seen = self.look();
            self.ready.lock().unwrap().push(seen);
        }
    }

    type Log = Arc<std::sync::Mutex<Vec<Seen>>>;

    /// Core with LKG core3 = -5 and an active candidate core4 = -5, and a
    /// script that delivers `events`. The flag of an event makes the
    /// hardware lose its settings just before that event is delivered.
    fn rig(
        events: Vec<(Option<SleepEvent>, bool)>,
        dir: &TempDir,
    ) -> (Shared, Box<dyn SleepEvents>, Log, Log) {
        let (modules, sim) = build(&SimConfig::default());
        let cfg = HwdConfig {
            state_dir: dir.path().join("state"),
            ..HwdConfig::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        let mut h = Hwd::for_test(modules, store, cfg);
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[change(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[change(C4, -5)], now).unwrap();
        let shared: Shared = Arc::new(Mutex::new(h));
        let seen: Log = Arc::default();
        let ready: Log = Arc::default();
        let script = Script {
            events: events.into(),
            hwd: shared.clone(),
            sim,
            seen: seen.clone(),
            ready: ready.clone(),
        };
        (shared, Box::new(script), seen, ready)
    }

    #[tokio::test]
    async fn sleep_guard_reverts_before_ready_and_reapplies_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, events, seen, ready) = rig(
            vec![
                (Some(SleepEvent::GoingToSleep), false),
                (Some(SleepEvent::Resumed), true),
            ],
            &dir,
        );
        run_sleep_guard(shared.clone(), events, vec![1, 3, 10]).await;

        // The platform was told only after the candidate was gone, and with
        // the core unlocked.
        assert_eq!(
            *ready.lock().unwrap(),
            vec![Seen {
                lock_free: true,
                sleeping: true,
                candidate: false,
                core3: -5,
                core4: 0
            }]
        );
        // Third request: after the resume was handled.
        assert_eq!(
            seen.lock().unwrap()[2],
            Seen {
                lock_free: true,
                sleeping: false,
                candidate: false,
                core3: -5,
                core4: 0
            }
        );
        assert!(!shared.lock().await.sleeping);
    }

    #[tokio::test]
    async fn sleep_guard_clears_sleeping_when_the_stream_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, events, _seen, ready) =
            rig(vec![(Some(SleepEvent::GoingToSleep), false)], &dir);
        run_sleep_guard(shared.clone(), events, vec![1, 3, 10]).await;
        assert_eq!(ready.lock().unwrap().len(), 1);
        assert!(!shared.lock().await.sleeping);
        assert_eq!(
            shared
                .lock()
                .await
                .apply_candidate(&[change(C4, -5)], Instant::now()),
            Ok(())
        );
    }

    use aituner_hw_api::{HwError, HwModule};
    use aituner_schema::{KnobSpec, Sample, ThermalLimit};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use tokio::sync::Notify;

    struct CountingFlaky {
        inner: Box<dyn HwModule>,
        not_ready: Arc<AtomicBool>,
        c3_attempts: Arc<AtomicU32>,
    }

    impl HwModule for CountingFlaky {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn hardware_id(&self) -> String {
            self.inner.hardware_id()
        }
        fn real_hardware(&self) -> bool {
            self.inner.real_hardware()
        }
        fn writable(&self) -> bool {
            self.inner.writable()
        }
        fn knobs(&self) -> Vec<KnobSpec> {
            self.inner.knobs()
        }
        fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
            self.inner.read_knob(id)
        }
        fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
            if id.as_str() == C3 {
                self.c3_attempts.fetch_add(1, Ordering::SeqCst);
            }
            if self.not_ready.load(Ordering::SeqCst) {
                return Err(HwError::NotReady("not ready".into()));
            }
            self.inner.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.inner.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.inner.thermal_limits()
        }
    }

    struct WaitingStream {
        events: VecDeque<(Option<SleepEvent>, bool)>,
        sim: SimHandle,
        done: Arc<Notify>,
    }

    impl SleepEvents for WaitingStream {
        fn next(&mut self) -> Pin<Box<dyn Future<Output = Option<SleepEvent>> + Send + '_>> {
            if let Some((event, reset)) = self.events.pop_front() {
                if reset {
                    self.sim.reset_to_factory();
                }
                Box::pin(ready(event))
            } else {
                let done = self.done.clone();
                Box::pin(async move {
                    done.notified().await;
                    None
                })
            }
        }

        fn ready_for_sleep(&mut self) {}
    }

    fn flaky_rig(
        dir: &TempDir,
        delays: Vec<u64>,
    ) -> (Shared, SimHandle, Arc<AtomicBool>, Arc<AtomicU32>) {
        let (modules, sim) = build(&SimConfig::default());
        let not_ready = Arc::new(AtomicBool::new(false));
        let c3_attempts = Arc::new(AtomicU32::new(0));
        let wrapped: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|inner| {
                Box::new(CountingFlaky {
                    inner,
                    not_ready: not_ready.clone(),
                    c3_attempts: c3_attempts.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();
        let cfg = HwdConfig {
            state_dir: dir.path().join("state"),
            resume_retry_delays_s: delays,
            ..HwdConfig::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        let mut h = Hwd::for_test(wrapped, store, cfg);
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[change(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        c3_attempts.store(0, Ordering::SeqCst);
        (Arc::new(Mutex::new(h)), sim, not_ready, c3_attempts)
    }

    #[tokio::test]
    async fn reapply_loop_uses_configured_delays() {
        tokio::time::pause();

        let dir = tempfile::tempdir().unwrap();
        let (shared, sim, not_ready, c3_attempts) = flaky_rig(&dir, vec![2, 5, 11]);
        let done = Arc::new(Notify::new());
        let stream = Box::new(WaitingStream {
            events: VecDeque::from([
                (Some(SleepEvent::GoingToSleep), false),
                (Some(SleepEvent::Resumed), true),
            ]),
            sim: sim.clone(),
            done: done.clone(),
        });

        not_ready.store(true, Ordering::SeqCst);
        let guard = tokio::spawn(run_sleep_guard(shared.clone(), stream, vec![2, 5, 11]));

        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 1);
        assert!(shared.lock().await.reapply_pending());

        tokio::time::advance(Duration::from_millis(1999)).await;
        tokio::task::yield_now().await;
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_millis(2)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 2);
        assert!(shared.lock().await.reapply_pending());
        assert!(shared.lock().await.status().kept_values_pending);

        tokio::time::advance(Duration::from_millis(4999)).await;
        tokio::task::yield_now().await;
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 2);

        tokio::time::advance(Duration::from_millis(2)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 3);

        not_ready.store(false, Ordering::SeqCst);
        tokio::time::advance(Duration::from_millis(10999)).await;
        tokio::task::yield_now().await;
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 3);

        tokio::time::advance(Duration::from_millis(2)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 4);
        assert!(!shared.lock().await.reapply_pending());
        assert!(!shared.lock().await.status().kept_values_pending);
        assert_eq!(sim.value(&k(C3)), -5);

        done.notify_one();
        guard.await.unwrap();
    }

    #[tokio::test]
    async fn stale_reapply_exits_on_generation_mismatch() {
        tokio::time::pause();

        let dir = tempfile::tempdir().unwrap();
        let (shared, _sim, not_ready, c3_attempts) = flaky_rig(&dir, vec![10]);

        not_ready.store(true, Ordering::SeqCst);
        let t0 = Instant::now();
        assert_eq!(
            shared.lock().await.reapply(t0, false),
            ReapplyOutcome::RetryLater
        );
        let gen0 = shared.lock().await.reapply_gen();

        // Spawn a single-delay task whose only attempt would pass `last_try = true`.
        let stale = tokio::spawn(run_reapply(shared.clone(), vec![10]));
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        // Before the 10s delay expires, a sleep/resume cycle supersedes gen0.
        {
            let mut core = shared.lock().await;
            core.prepare_for_sleep();
            assert_eq!(
                core.resume_after_sleep(t0 + Duration::from_secs(1)),
                ReapplyOutcome::RetryLater
            );
            assert_ne!(core.reapply_gen(), gen0);
        }
        c3_attempts.store(0, Ordering::SeqCst);

        tokio::time::advance(Duration::from_secs(11)).await;
        stale.await.unwrap();

        assert_eq!(c3_attempts.load(Ordering::SeqCst), 0);
        let core = shared.lock().await;
        assert!(core.reapply_pending());
        assert!(!core.status().monitor_only);
    }

    #[tokio::test]
    async fn sleep_guard_eof_lets_pending_reapply_finish() {
        tokio::time::pause();

        let dir = tempfile::tempdir().unwrap();
        let (shared, sim, not_ready, _c3_attempts) = flaky_rig(&dir, vec![2]);
        let done = Arc::new(Notify::new());
        // Deliver GoingToSleep, Resumed, and then immediate EOF (None).
        let stream = Box::new(WaitingStream {
            events: VecDeque::from([
                (Some(SleepEvent::GoingToSleep), false),
                (Some(SleepEvent::Resumed), true),
                (None, false),
            ]),
            sim: sim.clone(),
            done,
        });

        not_ready.store(true, Ordering::SeqCst);
        run_sleep_guard(shared.clone(), stream, vec![2]).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        assert!(shared.lock().await.reapply_pending());
        assert_eq!(sim.value(&k(C3)), 0);

        not_ready.store(false, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(3)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        assert!(!shared.lock().await.reapply_pending());
        assert_eq!(sim.value(&k(C3)), -5);
    }

    #[tokio::test]
    async fn factory_reset_clears_reapply_pending_and_stops_stale_reapply() {
        tokio::time::pause();

        let dir = tempfile::tempdir().unwrap();
        let (shared, _sim, not_ready, c3_attempts) = flaky_rig(&dir, vec![5]);

        not_ready.store(true, Ordering::SeqCst);
        assert_eq!(
            shared.lock().await.reapply(Instant::now(), false),
            ReapplyOutcome::RetryLater
        );
        let stale = tokio::spawn(run_reapply(shared.clone(), vec![5]));
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        not_ready.store(false, Ordering::SeqCst);
        {
            let mut core = shared.lock().await;
            core.factory_reset().unwrap();
            assert!(!core.reapply_pending());
            core.set_goal(Goal::CoolPerformance).unwrap();
            assert_eq!(
                core.apply_candidate(&[change(C4, -5)], Instant::now()),
                Ok(())
            );
        }
        c3_attempts.store(0, Ordering::SeqCst);

        tokio::time::advance(Duration::from_secs(6)).await;
        stale.await.unwrap();

        assert_eq!(c3_attempts.load(Ordering::SeqCst), 0);
        assert!(!shared.lock().await.reapply_pending());
    }

    #[tokio::test]
    async fn sleep_guard_abort_cancels_pending_reapply_task() {
        tokio::time::pause();

        let dir = tempfile::tempdir().unwrap();
        let (shared, sim, not_ready, c3_attempts) = flaky_rig(&dir, vec![5]);
        let done = Arc::new(Notify::new());
        let stream = Box::new(WaitingStream {
            events: VecDeque::from([
                (Some(SleepEvent::GoingToSleep), false),
                (Some(SleepEvent::Resumed), true),
            ]),
            sim,
            done,
        });

        not_ready.store(true, Ordering::SeqCst);
        let guard = tokio::spawn(run_sleep_guard(shared.clone(), stream, vec![5]));
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 1);

        guard.abort();
        let _ = guard.await;

        not_ready.store(false, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(6)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 1);
    }

    struct AsRealHardware(Box<dyn HwModule>);

    impl HwModule for AsRealHardware {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn hardware_id(&self) -> String {
            self.0.hardware_id()
        }
        fn real_hardware(&self) -> bool {
            true
        }
        fn writable(&self) -> bool {
            self.0.writable()
        }
        fn knobs(&self) -> Vec<KnobSpec> {
            self.0.knobs()
        }
        fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
            self.0.read_knob(id)
        }
        fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
            self.0.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.0.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.0.thermal_limits()
        }
    }

    #[tokio::test]
    async fn accept_risk_over_ipc_retries_not_ready() {
        tokio::time::pause();

        let dir = tempfile::tempdir().unwrap();
        let cfg = HwdConfig {
            state_dir: dir.path().join("state"),
            runtime_dir: dir.path().join("run"),
            resume_retry_delays_s: vec![2, 5],
            ..HwdConfig::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        let lkg = std::collections::BTreeMap::from([(k(C3), -5)]);
        store.write_json(crate::store::LKG, &lkg).unwrap();

        let (modules, sim) = build(&SimConfig::default());
        let not_ready = Arc::new(AtomicBool::new(false));
        let c3_attempts = Arc::new(AtomicU32::new(0));
        let wrapped: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|inner| {
                Box::new(CountingFlaky {
                    inner: Box::new(AsRealHardware(inner)),
                    not_ready: not_ready.clone(),
                    c3_attempts: c3_attempts.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();

        let h = Hwd::start(
            &cfg,
            wrapped,
            &aituner_platform::NoKernelLog,
            Instant::now(),
        )
        .unwrap();
        assert!(h.status().monitor_only);
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 0);
        let shared: Shared = Arc::new(Mutex::new(h));

        not_ready.store(true, Ordering::SeqCst);
        let req = RequestEnvelope {
            v: IPC_VERSION,
            id: 7,
            req: Request::AcceptRisk {
                text_version: aituner_schema::RISK_TEXT_VERSION,
            },
        };
        let line = serde_json::to_vec(&req).unwrap();
        let reply = answer(&shared, None, &line).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(reply.result, ResponseBody::Ok(Response::Done));
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 1);
        assert!(shared.lock().await.reapply_pending());
        assert!(!shared.lock().await.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), 0);

        not_ready.store(false, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(3)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        assert!(!shared.lock().await.reapply_pending());
        assert_eq!(c3_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(sim.value(&k(C3)), -5);
    }
}
