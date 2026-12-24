//! The service around the executor: the brain's local socket, the heartbeat
//! to the hardware daemon and the order in which everything ends.

use std::fs::File;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aituner_schema::{
    BRAIN_IPC_VERSION, BrainError, BrainRequest, BrainRequestEnvelope, BrainResponse,
    BrainResponseBody, BrainResponseEnvelope, BrainStatus,
};
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinHandle, JoinSet};

use crate::executor::{Command, ExecOutcome, Executor};
use crate::hwd_client::{HwdClient, spawn_heartbeat};
use crate::pace::PaceSetting;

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
    /// The pace setting: changed here, never through the commands, so that
    /// it cannot interrupt what the executor is doing.
    pub pace: Arc<PaceSetting>,
}

/// What the running service is made of.
pub struct Service {
    pub executor: Executor,
    /// The daemon the heartbeat goes to.
    pub hwd: Arc<dyn HwdClient>,
    pub heartbeat_interval: Duration,
    /// Bound with [`bind`] at `socket`.
    pub listener: UnixListener,
    pub socket: BoundSocket,
    /// Usually [`SHUTDOWN_DEADLINE`].
    pub shutdown_deadline: Duration,
}

/// Longest the executor may take to finish when the service is told to end.
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(45);

/// Name of the lock file inside the data directory.
const LOCK_FILE: &str = "brain.lock";

/// What tells one file from whatever may later be at the same path. The time
/// is part of it because a freed inode number can be given out again.
type Identity = (u64, u64, i64, i64);

fn identity(path: &Path) -> io::Result<Identity> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok((meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec()))
}

/// The socket file this process made.
#[derive(Debug)]
pub struct BoundSocket {
    path: PathBuf,
    identity: Identity,
}

impl BoundSocket {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the file, unless something else is at its path by now.
    pub fn remove(&self) {
        let removed = match identity(&self.path) {
            Ok(now) if now == self.identity => std::fs::remove_file(&self.path),
            Ok(_) => return,
            Err(e) => Err(e),
        };
        if let Err(e) = removed
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("brain: cannot remove {}: {e}", self.path.display());
        }
    }
}

/// What makes this process the one brain of its history, its socket and the
/// hardware service it drives.
pub struct Claim {
    pub lock: InstanceLock,
    pub listener: UnixListener,
    pub socket: BoundSocket,
}

/// Exclusive locks on the data directory and on the hardware service. They
/// must be held for as long as the process may touch the history or the
/// hardware; the system frees them when the process is gone, however it
/// ended.
#[derive(Debug)]
pub struct InstanceLock {
    /// A lock lasts as long as its file is open.
    _files: Vec<File>,
}

/// Takes an exclusive lock on the file at `path`, creating it if need be.
/// `Ok(None)` means somebody else holds it.
fn lock_file(path: &Path) -> io::Result<Option<File>> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(SOCKET_MODE)
        .open(path)?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Name of the lock file of the brain that drives the hardware service at
/// `hwd_socket`. Spelled out here, not hashed with the standard library's
/// hasher, whose result is free to change between versions of Rust.
fn hwd_lock_name(hwd_socket: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in hwd_socket.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("aituner-brain-{hash:016x}.lock")
}

impl InstanceLock {
    /// Locks `data_dir`, and the hardware service at `hwd_socket` for this
    /// user when there is a `runtime_dir` to keep that lock in. Without one
    /// a second brain with another data directory cannot be told apart.
    fn acquire(
        data_dir: &Path,
        hwd_socket: &Path,
        runtime_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let failed = |path: &Path, e: io::Error| format!("cannot lock {}: {e}", path.display());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(DIRECTORY_MODE)
            .create(data_dir)
            .map_err(|e| failed(data_dir, e))?;
        let mut files = Vec::new();
        match lock_file(&data_dir.join(LOCK_FILE)) {
            Ok(Some(file)) => files.push(file),
            Ok(None) => {
                return Err(format!(
                    "another aituner-brain is already using {}",
                    data_dir.display()
                ));
            }
            Err(e) => return Err(failed(data_dir, e)),
        }
        match runtime_dir {
            Some(dir) => {
                let path = dir.join(hwd_lock_name(hwd_socket));
                match lock_file(&path) {
                    Ok(Some(file)) => files.push(file),
                    Ok(None) => {
                        return Err(format!(
                            "another aituner-brain is already driving the hardware service at {}",
                            hwd_socket.display()
                        ));
                    }
                    Err(e) => return Err(failed(&path, e)),
                }
            }
            None => eprintln!(
                "aituner-brain: XDG_RUNTIME_DIR is not set, so a second brain with another \
                 data directory cannot be kept from driving the hardware service at {}",
                hwd_socket.display()
            ),
        }
        Ok(Self { _files: files })
    }
}

/// Locks `data_dir` and the hardware service at `hwd_socket`, and only then
/// binds the socket at `socket`: a second brain is refused before it touches
/// either, also while the first one is no longer listening because it is
/// shutting down.
pub fn claim(
    data_dir: &Path,
    socket: &Path,
    hwd_socket: &Path,
    runtime_dir: Option<&Path>,
) -> Result<Claim, String> {
    let lock = InstanceLock::acquire(data_dir, hwd_socket, runtime_dir)?;
    let (listener, bound) =
        bind(socket).map_err(|e| format!("cannot open socket {}: {e}", socket.display()))?;
    Ok(Claim {
        lock,
        listener,
        socket: bound,
    })
}

/// Creates the brain's socket at `path`. Missing directories are created and a
/// socket file nobody listens on any more is replaced. A socket another
/// instance is listening on fails with `AddrInUse`; anything else at `path`
/// fails too and is left alone. Must run inside a tokio runtime.
pub fn bind(path: &Path) -> io::Result<(UnixListener, BoundSocket)> {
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
    let socket = BoundSocket {
        path: path.to_path_buf(),
        identity: identity(path)?,
    };
    Ok((listener, socket))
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
            let mut status = control.status.borrow().clone();
            // The pace may have changed since the executor last published.
            status.consult_pace = control.pace.current();
            return Ok(BrainResponse::Status(Box::new(status)));
        }
        BrainRequest::SetConsultPace { pace } => {
            return control
                .pace
                .set(pace)
                .map(|()| BrainResponse::Done)
                .map_err(|message| BrainError::Internal { message });
        }
        BrainRequest::Start { goal, test_mode } => Command::Start { goal, test_mode },
        BrainRequest::Stop => Command::Stop,
        // A trial that waits is tested now, and what is held back may be tried
        // again; the status says whether there is any, whatever else the brain
        // is waiting for.
        BrainRequest::TestNow => {
            let status = control.status.borrow();
            if !status.trial_waits && status.loads_held.is_none() {
                return Err(BrainError::NothingToTest);
            }
            Command::TestNow
        }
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

/// Runs the executor behind the socket until a message arrives on `stops`.
///
/// Then the command channel is closed, which makes the executor judge a
/// running trial and take its candidate off; the heartbeat goes on until it
/// has done so, and the socket is removed last. A second message, or the
/// shutdown deadline, gives the executor up: the heartbeat stops and the
/// daemon takes the candidate off by itself. `Err` means that, or that the
/// service ended without being asked to.
pub async fn run_service(service: Service, mut stops: mpsc::Receiver<()>) -> Result<(), String> {
    let Service {
        mut executor,
        hwd,
        heartbeat_interval,
        listener,
        socket,
        shutdown_deadline,
    } = service;
    let (commands, inbox) = mpsc::channel(COMMAND_QUEUE);
    // The server holds the only sender: ending it closes the channel.
    let control = BrainControl {
        commands,
        status: executor.subscribe(),
        pace: executor.pace(),
    };
    let mut server = tokio::spawn(serve(listener, control, MAX_LINE_BYTES));
    let task = tokio::spawn(async move { executor.run(inbox).await });
    let heartbeat = spawn_heartbeat(hwd, heartbeat_interval);
    let (executor_abort, heartbeat_abort) = (task.abort_handle(), heartbeat.abort_handle());
    let ended = with_heartbeat(task, heartbeat);
    tokio::pin!(ended);

    let (outcome, asked) = tokio::select! {
        _ = stops.recv() => (None, true),
        outcome = &mut ended => (Some(outcome), false),
        // Only a panic ends the server; the executor then sees the channel
        // close and ends too.
        _ = &mut server => (None, false),
    };
    server.abort();
    let outcome = match outcome {
        Some(outcome) => Ok(outcome),
        None => tokio::select! {
            outcome = &mut ended => Ok(outcome),
            Some(()) = stops.recv() => Err("told a second time to end"),
            () = tokio::time::sleep(shutdown_deadline) => Err("the executor did not finish in time"),
        },
    };
    if outcome.is_err() {
        heartbeat_abort.abort();
        executor_abort.abort();
    }
    socket.remove();
    match outcome {
        Ok(Ok(ExecOutcome::Stopped)) if asked => Ok(()),
        Ok(Ok(ExecOutcome::Stopped)) => Err("the socket server stopped".into()),
        Ok(Ok(ExecOutcome::MachineCrashed)) => {
            Err("the computer is going down under a test".into())
        }
        Ok(Err(e)) => Err(format!("the executor failed: {e}")),
        Err(why) => Err(format!(
            "{why}; the daemon takes the candidate off once the heartbeat is missed"
        )),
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

    #[tokio::test]
    async fn only_the_socket_this_process_made_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brain.sock");
        let (first, old) = bind(&path).unwrap();
        drop(first);
        let (_second, new) = bind(&path).unwrap();

        old.remove();
        assert!(path.exists());
        new.remove();
        assert!(!path.exists());
        new.remove();
    }

    #[tokio::test]
    async fn a_second_brain_is_refused_while_the_first_one_lives() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let socket = dir.path().join("brain.sock");
        let hwd = dir.path().join("hwd.sock");
        let first = claim(&data, &socket, &hwd, Some(dir.path())).unwrap();
        // Shutting down: nobody listens, but the executor still works.
        let Claim { lock, listener, .. } = first;
        drop(listener);
        let made = std::fs::metadata(&socket).unwrap().modified().unwrap();

        let refused = claim(&data, &socket, &hwd, Some(dir.path()))
            .err()
            .expect("refused");

        assert!(refused.contains("already"), "{refused}");
        assert!(refused.contains(data.to_str().unwrap()), "{refused}");
        let now = std::fs::metadata(&socket).unwrap().modified().unwrap();
        assert_eq!(now, made, "the socket was replaced");
        // Another socket does not make the same history free.
        let other = dir.path().join("other.sock");
        assert!(claim(&data, &other, &hwd, Some(dir.path())).is_err());
        assert!(!dir.path().join("other.sock").exists());

        drop(lock);
        claim(&data, &socket, &hwd, Some(dir.path())).unwrap();
    }

    #[tokio::test]
    async fn a_second_brain_is_refused_for_the_same_hardware_service() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        std::fs::create_dir(&runtime).unwrap();
        let hwd = dir.path().join("hwd.sock");
        let first = claim(
            &dir.path().join("data-a"),
            &dir.path().join("a.sock"),
            &hwd,
            Some(&runtime),
        )
        .unwrap();

        // Another data directory and socket do not make it another brain.
        let refused = claim(
            &dir.path().join("data-b"),
            &dir.path().join("b.sock"),
            &hwd,
            Some(&runtime),
        )
        .err()
        .expect("refused");
        assert!(refused.contains("hardware service"), "{refused}");
        assert!(refused.contains(hwd.to_str().unwrap()), "{refused}");
        assert!(!dir.path().join("b.sock").exists());

        // A brain for another hardware service is a different matter.
        let elsewhere = dir.path().join("other-hwd.sock");
        claim(
            &dir.path().join("data-c"),
            &dir.path().join("c.sock"),
            &elsewhere,
            Some(&runtime),
        )
        .unwrap();

        // Gone with its holder.
        drop(first);
        claim(
            &dir.path().join("data-b"),
            &dir.path().join("b.sock"),
            &hwd,
            Some(&runtime),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn the_data_directory_is_made_private() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("a/data");
        let _claim = claim(
            &data,
            &dir.path().join("a.sock"),
            &dir.path().join("h"),
            None,
        )
        .unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&data.join(LOCK_FILE)), 0o600);
    }

    #[tokio::test]
    async fn without_a_runtime_directory_only_the_data_directory_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let hwd = dir.path().join("hwd.sock");
        let _first = claim(
            &dir.path().join("data-a"),
            &dir.path().join("a.sock"),
            &hwd,
            None,
        )
        .unwrap();
        claim(
            &dir.path().join("data-b"),
            &dir.path().join("b.sock"),
            &hwd,
            None,
        )
        .unwrap();
    }

    #[test]
    fn the_hardware_lock_is_private_and_named_after_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let a = Path::new("/run/aituner/hwd.sock");
        let b = Path::new("/run/aituner/other.sock");
        assert_ne!(hwd_lock_name(a), hwd_lock_name(b));
        assert_eq!(hwd_lock_name(a), hwd_lock_name(a));

        let _lock = InstanceLock::acquire(&dir.path().join("data"), a, Some(dir.path())).unwrap();
        let mode = std::fs::metadata(dir.path().join(hwd_lock_name(a)))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
