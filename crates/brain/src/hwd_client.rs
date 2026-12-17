//! The client of the hardware daemon's local socket.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aituner_ai::BoxFuture;
use aituner_schema::{
    ApiError, Event, Goal, IPC_VERSION, KnobChange, KnobState, Request, RequestEnvelope, Response,
    ResponseBody, ResponseEnvelope, Sample, Status,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// How long one request may take before the daemon counts as unavailable.
pub const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a request to the daemon failed.
#[derive(Debug, thiserror::Error)]
pub enum HwdError {
    /// The daemon could not be reached or did not answer completely in time.
    #[error("hardware daemon unavailable: {0}")]
    Unavailable(String),
    /// The daemon refused the request.
    #[error("hardware daemon refused the request: {0}")]
    Api(ApiError),
    /// The daemon answered with something this client does not understand.
    #[error("unexpected answer from the hardware daemon: {0}")]
    Protocol(String),
}

/// What the daemon says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloInfo {
    /// Protocol version.
    pub version: u32,
    pub daemon_version: String,
}

/// The operations of the hardware daemon.
pub trait HwdClient: Send + Sync {
    fn hello(&self) -> BoxFuture<'_, Result<HelloInfo, HwdError>>;
    fn status(&self) -> BoxFuture<'_, Result<Status, HwdError>>;
    fn knobs(&self) -> BoxFuture<'_, Result<Vec<KnobState>, HwdError>>;
    fn telemetry(&self) -> BoxFuture<'_, Result<Vec<Sample>, HwdError>>;
    fn set_goal(&self, goal: Goal) -> BoxFuture<'_, Result<(), HwdError>>;
    fn set_goal_if_no_candidate(&self, _goal: Goal) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async {
            Err(HwdError::Protocol(
                "conditional goal change unsupported".into(),
            ))
        })
    }
    fn set_goal_if_reset_unchanged(
        &self,
        _goal: Goal,
        _factory_reset_id: String,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async {
            Err(HwdError::Protocol(
                "reset-guarded goal change unsupported".into(),
            ))
        })
    }
    /// Puts `changes` on the hardware on trial.
    fn apply_candidate(&self, changes: Vec<KnobChange>) -> BoxFuture<'_, Result<(), HwdError>>;
    /// Applies only if the daemon still has exactly the validated knob state.
    fn apply_candidate_if_unchanged(
        &self,
        _changes: Vec<KnobChange>,
        _expected: Vec<KnobState>,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async {
            Err(HwdError::Api(ApiError::Malformed {
                message: "conditional apply unsupported".into(),
            }))
        })
    }
    /// Reserves an identity without writing hardware, so it can be saved first.
    fn reserve_candidate(&self) -> BoxFuture<'_, Result<String, HwdError>> {
        Box::pin(async { Err(HwdError::Protocol("owned candidates unsupported".into())) })
    }
    fn apply_reserved_candidate(
        &self,
        _candidate_id: String,
        _changes: Vec<KnobChange>,
        _expected: Vec<KnobState>,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async { Err(HwdError::Protocol("owned candidates unsupported".into())) })
    }
    fn apply_owned_candidate(
        &self,
        changes: Vec<KnobChange>,
        expected: Vec<KnobState>,
    ) -> BoxFuture<'_, Result<String, HwdError>> {
        Box::pin(async move {
            let id = self.reserve_candidate().await?;
            self.apply_reserved_candidate(id.clone(), changes, expected)
                .await?;
            Ok(id)
        })
    }
    fn promote_owned(&self, _candidate_id: String) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async { Err(HwdError::Protocol("owned candidates unsupported".into())) })
    }
    fn revert_owned(&self, _candidate_id: String) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async { Err(HwdError::Protocol("owned candidates unsupported".into())) })
    }
    fn mark_failed_owned(
        &self,
        _candidate_id: String,
        _note: String,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async { Err(HwdError::Protocol("owned candidates unsupported".into())) })
    }
    /// Makes the candidate the last-known-good setting.
    fn promote(&self) -> BoxFuture<'_, Result<(), HwdError>>;
    /// Takes the candidate back to the last-known-good setting.
    fn revert(&self) -> BoxFuture<'_, Result<(), HwdError>>;
    /// Takes the candidate back and records its values as failed.
    fn mark_failed(&self, note: String) -> BoxFuture<'_, Result<(), HwdError>>;
    fn heartbeat(&self) -> BoxFuture<'_, Result<(), HwdError>>;
    /// Events with a sequence number above `seq`.
    fn events_since(&self, seq: u64) -> BoxFuture<'_, Result<Vec<Event>, HwdError>>;
}

/// [`HwdClient`] over the daemon's Unix socket, one connection per request.
#[derive(Debug)]
pub struct SocketHwdClient {
    path: PathBuf,
    next_id: AtomicU64,
}

impl SocketHwdClient {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            next_id: AtomicU64::new(1),
        }
    }

    async fn call(&self, req: Request) -> Result<Response, HwdError> {
        let request = RequestEnvelope {
            v: IPC_VERSION,
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            req,
        };
        exchange(&self.path, &request, SOCKET_READ_TIMEOUT).await
    }

    /// A request whose only successful answer is `done`.
    fn command(&self, req: Request) -> BoxFuture<'_, Result<(), HwdError>> {
        Box::pin(async move {
            match self.call(req).await? {
                Response::Done => Ok(()),
                other => Err(unexpected(&other)),
            }
        })
    }
}

impl HwdClient for SocketHwdClient {
    fn hello(&self) -> BoxFuture<'_, Result<HelloInfo, HwdError>> {
        Box::pin(async move {
            match self.call(Request::Hello).await? {
                Response::Hello {
                    version,
                    daemon_version,
                } => Ok(HelloInfo {
                    version,
                    daemon_version,
                }),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn status(&self) -> BoxFuture<'_, Result<Status, HwdError>> {
        Box::pin(async move {
            match self.call(Request::GetStatus).await? {
                Response::Status(status) => Ok(status),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn knobs(&self) -> BoxFuture<'_, Result<Vec<KnobState>, HwdError>> {
        Box::pin(async move {
            match self.call(Request::ListKnobs).await? {
                Response::Knobs { knobs } => Ok(knobs),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn telemetry(&self) -> BoxFuture<'_, Result<Vec<Sample>, HwdError>> {
        Box::pin(async move {
            match self.call(Request::ReadTelemetry).await? {
                Response::Telemetry { samples } => Ok(samples),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn set_goal(&self, goal: Goal) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::SetGoal { goal })
    }

    fn set_goal_if_no_candidate(&self, goal: Goal) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::SetGoalIfNoCandidate { goal })
    }

    fn set_goal_if_reset_unchanged(
        &self,
        goal: Goal,
        factory_reset_id: String,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::SetGoalIfResetUnchanged {
            goal,
            factory_reset_id,
        })
    }

    fn apply_candidate(&self, changes: Vec<KnobChange>) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::ApplyCandidate { changes })
    }

    fn apply_candidate_if_unchanged(
        &self,
        changes: Vec<KnobChange>,
        expected: Vec<KnobState>,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        let expected = expected
            .iter()
            .map(aituner_schema::knob::GuardKnob::from)
            .collect();
        self.command(Request::ApplyCandidateIfUnchanged { changes, expected })
    }

    fn reserve_candidate(&self) -> BoxFuture<'_, Result<String, HwdError>> {
        Box::pin(async move {
            match self.call(Request::ReserveCandidate).await? {
                Response::CandidateReserved { candidate_id } => Ok(candidate_id),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn apply_reserved_candidate(
        &self,
        candidate_id: String,
        changes: Vec<KnobChange>,
        expected: Vec<KnobState>,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        let expected = expected
            .iter()
            .map(aituner_schema::knob::GuardKnob::from)
            .collect();
        self.command(Request::ApplyOwnedCandidateIfUnchanged {
            candidate_id,
            changes,
            expected,
        })
    }

    fn promote_owned(&self, candidate_id: String) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::PromoteOwnedCandidate { candidate_id })
    }

    fn revert_owned(&self, candidate_id: String) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::RevertOwnedCandidate { candidate_id })
    }

    fn mark_failed_owned(
        &self,
        candidate_id: String,
        note: String,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::MarkOwnedCandidateFailed { candidate_id, note })
    }

    fn promote(&self) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::PromoteCandidate)
    }

    fn revert(&self) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::RevertToLkg)
    }

    fn mark_failed(&self, note: String) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::MarkCandidateFailed { note })
    }

    fn heartbeat(&self) -> BoxFuture<'_, Result<(), HwdError>> {
        self.command(Request::Heartbeat)
    }

    fn events_since(&self, seq: u64) -> BoxFuture<'_, Result<Vec<Event>, HwdError>> {
        Box::pin(async move {
            match self.call(Request::GetEvents { since_seq: seq }).await? {
                Response::Events { events } => Ok(events),
                other => Err(unexpected(&other)),
            }
        })
    }
}

fn unexpected(response: &Response) -> HwdError {
    HwdError::Protocol(format!("unexpected response {response:?}"))
}

/// Sends one request line on a new connection and returns the successful
/// answer, giving up after `limit`.
async fn exchange(
    path: &Path,
    request: &RequestEnvelope,
    limit: Duration,
) -> Result<Response, HwdError> {
    let mut line = serde_json::to_vec(request)
        .map_err(|e| HwdError::Protocol(format!("cannot encode the request: {e}")))?;
    line.push(b'\n');
    let answer = tokio::time::timeout(limit, round_trip(path, &line))
        .await
        .map_err(|_| HwdError::Unavailable(format!("no answer within {limit:?}")))?
        .map_err(|e| HwdError::Unavailable(format!("{}: {e}", path.display())))?;

    let value: serde_json::Value = serde_json::from_slice(&answer)
        .map_err(|e| HwdError::Protocol(format!("unreadable answer: {e}")))?;
    // Checked before the answer is decoded: another protocol version may
    // carry events or answers this one does not know.
    if let Some(v) = value.get("v").and_then(serde_json::Value::as_u64)
        && v != u64::from(IPC_VERSION)
    {
        return Err(HwdError::Protocol(format!(
            "protocol version {v}, expected {IPC_VERSION}"
        )));
    }
    let envelope: ResponseEnvelope = serde_json::from_value(value)
        .map_err(|e| HwdError::Protocol(format!("unreadable answer: {e}")))?;
    if envelope.v != IPC_VERSION {
        return Err(HwdError::Protocol(format!(
            "protocol version {}, expected {IPC_VERSION}",
            envelope.v
        )));
    }
    match (envelope.id, envelope.result) {
        (Some(id), _) if id != request.id => Err(HwdError::Protocol(format!(
            "answer to request {id}, expected {}",
            request.id
        ))),
        // The daemon has no id to echo when it could not parse the request.
        (_, ResponseBody::Err(e)) => Err(HwdError::Api(e)),
        (None, ResponseBody::Ok(_)) => Err(HwdError::Protocol("answer without an id".into())),
        (Some(_), ResponseBody::Ok(response)) => Ok(response),
    }
}

/// Writes `line` to a new connection and reads one complete line back.
async fn round_trip(path: &Path, line: &[u8]) -> io::Result<Vec<u8>> {
    let mut stream = BufReader::new(UnixStream::connect(path).await?);
    stream.write_all(line).await?;
    let mut answer = Vec::new();
    stream.read_until(b'\n', &mut answer).await?;
    if !answer.ends_with(b"\n") {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection closed before a complete answer",
        ));
    }
    Ok(answer)
}

/// Sends a heartbeat every `interval`, which must not be zero, until the
/// task is aborted. A failed heartbeat is printed and the next one is still
/// sent.
pub fn spawn_heartbeat(client: Arc<dyn HwdClient>, interval: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(interval);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if let Err(e) = client.heartbeat().await {
                eprintln!("brain: heartbeat failed: {e}");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use tokio::net::UnixListener;

    use super::*;

    #[tokio::test]
    async fn silent_daemon_times_out_as_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hwd.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let request = RequestEnvelope {
            v: IPC_VERSION,
            id: 1,
            req: Request::Hello,
        };

        let result = exchange(&path, &request, Duration::from_millis(50)).await;

        assert!(
            matches!(result, Err(HwdError::Unavailable(_))),
            "{result:?}"
        );
    }
}
