//! The service around the executor: the brain's local socket, the heartbeat
//! to the hardware daemon and the order in which everything ends.

use std::future::Future;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aituner_schema::{
    BRAIN_IPC_VERSION, BrainError, BrainRequest, BrainRequestEnvelope, BrainResponse,
    BrainResponseBody, BrainResponseEnvelope, BrainStatus,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinHandle, JoinSet};

use crate::executor::{Command, ExecOutcome, Executor};
use crate::hwd_client::{HwdClient, spawn_heartbeat};

/// Longest request line a client may send.
pub const MAX_LINE_BYTES: usize = 64 * 1024;
/// How long a connection closed for an oversized line keeps discarding the
/// client's remaining input, so the client reads the error and a clean end of
/// stream rather than a reset.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Pause after a failed `accept`, so a lasting error does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// Commands that may wait for the executor to take them.
const COMMAND_QUEUE: usize = 8;
/// The socket and its directory are for the user alone.
const SOCKET_MODE: u32 = 0o600;
const DIRECTORY_MODE: u32 = 0o700;

/// What the socket reaches the executor through.
#[derive(Clone)]
pub struct BrainControl {
    pub commands: mpsc::Sender<Command>,
    pub status: watch::Receiver<BrainStatus>,
}

/// What the running service is made of.
pub struct Service {
    pub executor: Executor,
    /// The daemon the heartbeat goes to.
    pub hwd: Arc<dyn HwdClient>,
    pub heartbeat_interval: Duration,
    /// Bound with [`bind`] at `socket`.
    pub listener: UnixListener,
    pub socket: PathBuf,
}

/// Creates the brain's socket at `path`. Missing directories are created and a
/// socket file nobody listens on any more is replaced. A socket another
/// instance is listening on fails with `AddrInUse`; anything else at `path`
/// fails too and is left alone. Must run inside a tokio runtime.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(DIRECTORY_MODE)
            .create(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "another aituner-brain is already listening",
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
                "something that is not a socket is there",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
    Ok(listener)
}

/// Answers one request line per response line on every connection, forever.
///
/// The connections belong to this future: dropping it ends them too, so that
/// no client keeps the command channel open.
pub async fn serve(listener: UnixListener, control: BrainControl, max_line_bytes: usize) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let control = control.clone();
                    connections.spawn(async move {
                        if let Err(e) = connection(stream, control, max_line_bytes).await {
                            eprintln!("brain: connection ended with error: {e}");
                        }
                    });
                }
                Err(e) => {
                    eprintln!("brain: accept failed: {e}");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            },
            // Forgets the connections that have ended.
            Some(_) = connections.join_next() => {}
        }
    }
}

/// Serves one client until it closes the connection or sends a line longer
/// than `max_line_bytes`. A final line without a newline is still answered.
async fn connection(
    stream: UnixStream,
    control: BrainControl,
    max_line_bytes: usize,
) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    // One byte over the limit tells a line that is too long from one that is
    // exactly at the limit.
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
                let message = format!("line longer than {max_line_bytes} bytes");
                let reply = envelope(None, Err(BrainError::Malformed { message }));
                send(&mut write, &reply).await?;
                write.shutdown().await?;
                drain(&mut reader).await;
                return Ok(());
            }
            None => &buf[..],
        };
        let reply = answer(&control, line).await;
        send(&mut write, &reply).await?;
    }
}

/// Turns one request line into its response.
async fn answer(control: &BrainControl, line: &[u8]) -> BrainResponseEnvelope {
    let value: serde_json::Value = match serde_json::from_slice(line) {
        Ok(value) => value,
        Err(e) => return envelope(None, Err(malformed(e))),
    };
    let id = value.get("id").and_then(serde_json::Value::as_u64);
    let mismatch = BrainError::VersionMismatch {
        expected: BRAIN_IPC_VERSION,
    };
    // Checked before the request is decoded: another protocol version may
    // carry requests this one does not know.
    if let Some(v) = value.get("v").and_then(serde_json::Value::as_u64)
        && v != u64::from(BRAIN_IPC_VERSION)
    {
        return envelope(id, Err(mismatch));
    }
    let request: BrainRequestEnvelope = match serde_json::from_value(value) {
        Ok(request) => request,
        Err(e) => return envelope(id, Err(malformed(e))),
    };
    // An envelope in array form gets past the check above.
    if request.v != BRAIN_IPC_VERSION {
        return envelope(Some(request.id), Err(mismatch));
    }
    envelope(Some(request.id), handle(control, request.req).await)
}

/// A start or a stop is done once the executor has been handed it.
async fn handle(control: &BrainControl, req: BrainRequest) -> Result<BrainResponse, BrainError> {
    let command = match req {
        BrainRequest::GetStatus => {
            return Ok(BrainResponse::Status(control.status.borrow().clone()));
        }
        BrainRequest::Start { goal, test_mode } => Command::Start { goal, test_mode },
        BrainRequest::Stop => Command::Stop,
    };
    match control.commands.send(command).await {
        Ok(()) => Ok(BrainResponse::Done),
        Err(_) => Err(BrainError::Internal {
            message: "the brain is shutting down".into(),
        }),
    }
}

fn malformed(e: serde_json::Error) -> BrainError {
    BrainError::Malformed {
        message: e.to_string(),
    }
}

fn envelope(id: Option<u64>, result: Result<BrainResponse, BrainError>) -> BrainResponseEnvelope {
    BrainResponseEnvelope {
        v: BRAIN_IPC_VERSION,
        id,
        result: match result {
            Ok(response) => BrainResponseBody::Ok(response),
            Err(e) => BrainResponseBody::Err(e),
        },
    }
}

async fn send(write: &mut OwnedWriteHalf, reply: &BrainResponseEnvelope) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(reply).map_err(io::Error::other)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await
}

/// Discards what the client still sends, until it closes or
/// [`DRAIN_TIMEOUT`] passes.
async fn drain<R: AsyncRead + Unpin>(reader: &mut R) {
    let mut scratch = [0u8; 4096];
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while matches!(reader.read(&mut scratch).await, Ok(n) if n > 0) {}
    })
    .await;
}

/// Runs the executor behind the socket until `shutdown` resolves.
///
/// Then the command channel is closed, which makes the executor judge a
/// running trial and take its candidate off; the heartbeat goes on until it
/// has done so, and the socket is removed last. `Err` means the service ended
/// by itself.
pub async fn run_service(
    service: Service,
    shutdown: impl Future<Output = ()>,
) -> Result<(), String> {
    let Service {
        mut executor,
        hwd,
        heartbeat_interval,
        listener,
        socket,
    } = service;
    let (commands, inbox) = mpsc::channel(COMMAND_QUEUE);
    // The server holds the only sender: ending it closes the channel.
    let control = BrainControl {
        commands,
        status: executor.subscribe(),
    };
    let mut server = tokio::spawn(serve(listener, control, MAX_LINE_BYTES));
    let task = tokio::spawn(async move { executor.run(inbox).await });
    let heartbeat = spawn_heartbeat(hwd, heartbeat_interval);
    let ended = with_heartbeat(task, heartbeat);
    tokio::pin!(ended);

    let (outcome, asked) = tokio::select! {
        () = shutdown => {
            server.abort();
            (ended.await, true)
        }
        outcome = &mut ended => (outcome, false),
        // Only a panic ends the server; the executor then sees the channel
        // close and ends too.
        _ = &mut server => (ended.await, false),
    };
    server.abort();
    if let Err(e) = std::fs::remove_file(&socket)
        && e.kind() != io::ErrorKind::NotFound
    {
        eprintln!("brain: cannot remove {}: {e}", socket.display());
    }
    match outcome {
        Ok(ExecOutcome::Stopped) if asked => Ok(()),
        Ok(ExecOutcome::Stopped) => Err("the socket server stopped".into()),
        Ok(ExecOutcome::MachineCrashed) => Err("the computer is going down under a test".into()),
        Err(e) => Err(format!("the executor failed: {e}")),
    }
}

/// Waits for the executor and then stops the heartbeat, so that a daemon
/// never hears from a brain that no longer works. Also when it panicked.
pub async fn with_heartbeat<T>(
    executor: JoinHandle<T>,
    heartbeat: JoinHandle<()>,
) -> Result<T, JoinError> {
    let ended = executor.await;
    heartbeat.abort();
    // Cancelled, as asked.
    let _ = heartbeat.await;
    ended
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[tokio::test]
    async fn bind_makes_a_private_socket_and_replaces_only_a_dead_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/brain.sock");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let first = bind(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        // Somebody listens: the socket is theirs.
        assert_eq!(bind(&path).unwrap_err().kind(), io::ErrorKind::AddrInUse);
        // Nobody does any more: left over.
        drop(first);
        assert!(path.exists());
        bind(&path).unwrap();

        let file = dir.path().join("file");
        std::fs::write(&file, "keep").unwrap();
        assert_eq!(
            bind(&file).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }
}
