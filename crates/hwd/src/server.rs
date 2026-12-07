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

use aituner_schema::{
    ApiError, IPC_VERSION, Request, RequestEnvelope, Response, ResponseBody, ResponseEnvelope,
    RevertReason,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

use crate::core::Hwd;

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
        Request::ApplyCandidate { changes } => {
            hwd.apply_candidate(&changes, Instant::now())?;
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
            return Err(ApiError::Platform {
                message: "watchdog control is not available".into(),
            });
        }
    })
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
pub async fn serve(listener: UnixListener, hwd: Shared, max_line_bytes: usize) -> io::Result<()> {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let hwd = hwd.clone();
                tokio::spawn(async move {
                    if let Err(e) = connection(stream, hwd, max_line_bytes).await {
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

/// Serves one client until it closes the connection or sends a line longer
/// than `max_line_bytes`. A final line without a newline is still answered.
async fn connection(stream: UnixStream, hwd: Shared, max_line_bytes: usize) -> io::Result<()> {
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
        let reply = answer(&hwd, line).await;
        send(&mut write, &reply).await?;
    }
}

/// Turns one request line into its response. The core is locked only for
/// a request that parsed, and only while it is handled.
async fn answer(hwd: &Shared, line: &[u8]) -> ResponseEnvelope {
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
    let result = {
        let mut core = hwd.lock().await;
        handle(&mut core, request.req)
    };
    envelope(Some(request.id), result)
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
