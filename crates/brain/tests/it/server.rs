//! The service: its socket, the heartbeat and how it ends.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::BoxFuture;
use aituner_ai::testing::FakeProvider;
use aituner_brain::{
    BenchError, BenchRun, BrainConfig, CancelToken, Env, HwdClient, Interrupt, MAX_LINE_BYTES,
    Observation, ProviderSource, Service, SocketHwdClient, TestBench, bind, provider_source,
    run_service, spawn_heartbeat, with_heartbeat,
};
use aituner_platform::{KernelError, MemorySecretStore};
use aituner_schema::{
    BRAIN_IPC_VERSION, BrainError, BrainRequest, BrainRequestEnvelope, BrainResponse,
    BrainResponseBody, BrainResponseEnvelope, BrainStatus, Goal, Stage, TestMode, WaitReason,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::executor::{C0, EndlessBench, Parts, Rig, good_model};
use crate::support::{CountingHwd, SimHwd, clean_observation};
use crate::trial::{goal_set, with_trial};

const LIMIT: Duration = Duration::from_secs(20);
const HEARTBEAT: Duration = Duration::from_millis(10);
/// Long enough for several heartbeats.
const SOME_BEATS: Duration = Duration::from_millis(150);

/// A running service and the way to tell it to end.
struct Running {
    socket: PathBuf,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<(), String>>,
}

impl Running {
    async fn end(self) -> Result<(), String> {
        self.shutdown.send(()).expect("the service runs");
        tokio::time::timeout(LIMIT, self.task)
            .await
            .expect("the service ends")
            .expect("the service does not panic")
    }
}

fn start(rig: &Rig, parts: Parts, providers: ProviderSource) -> Running {
    let socket = rig.dir.path().join("brain/brain.sock");
    let hwd = parts.hwd.clone();
    let service = Service {
        executor: rig.executor(parts, providers),
        hwd,
        heartbeat_interval: HEARTBEAT,
        listener: bind(&socket).unwrap(),
        socket: socket.clone(),
    };
    let (shutdown, told) = oneshot::channel::<()>();
    let task = tokio::spawn(run_service(service, async {
        let _ = told.await;
    }));
    Running {
        socket,
        shutdown,
        task,
    }
}

fn counting(hwd: &SimHwd) -> Arc<CountingHwd> {
    Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))))
}

/// Writes `line` on a new connection and returns the answer.
async fn send_line(socket: &Path, line: &[u8]) -> BrainResponseEnvelope {
    let exchange = async {
        let mut stream = BufReader::new(UnixStream::connect(socket).await.unwrap());
        stream.write_all(line).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        let mut answer = String::new();
        stream.read_line(&mut answer).await.unwrap();
        serde_json::from_str(&answer).expect("an envelope")
    };
    tokio::time::timeout(LIMIT, exchange)
        .await
        .expect("an answer")
}

async fn ask(socket: &Path, req: BrainRequest) -> BrainResponseBody {
    let request = BrainRequestEnvelope {
        v: BRAIN_IPC_VERSION,
        id: 7,
        req,
    };
    let answer = send_line(socket, &serde_json::to_vec(&request).unwrap()).await;
    assert_eq!((answer.v, answer.id), (BRAIN_IPC_VERSION, Some(7)));
    answer.result
}

async fn status(socket: &Path) -> BrainStatus {
    match ask(socket, BrainRequest::GetStatus).await {
        BrainResponseBody::Ok(BrainResponse::Status(status)) => status,
        other => panic!("{other:?}"),
    }
}

async fn status_until(socket: &Path, pred: impl Fn(&BrainStatus) -> bool) -> BrainStatus {
    let wait = async {
        loop {
            let now = status(socket).await;
            if pred(&now) {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT, wait).await.expect("reached")
}

const START: BrainRequest = BrainRequest::Start {
    goal: Goal::CoolQuiet,
    test_mode: TestMode::NormalUse,
};

#[tokio::test]
async fn status_over_socket() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());

    let now = status(&service.socket).await;
    assert_eq!(now.stage, Stage::Stopped);
    assert_eq!(now.goal, None);

    // One connection serves one request after another.
    let line = br#"{"v":1,"id":1,"req":{"type":"get_status"}}"#;
    let mut stream = BufReader::new(UnixStream::connect(&service.socket).await.unwrap());
    for _ in 0..2 {
        stream.write_all(line).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        let mut answer = String::new();
        stream.read_line(&mut answer).await.unwrap();
        assert!(answer.contains(r#""stage":"stopped""#), "{answer}");
    }
    service.end().await.unwrap();
}

#[tokio::test]
async fn start_then_status_shows_waiting_no_key() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let dir = tempfile::tempdir().unwrap();
    let env = Env {
        runtime_dir: Some(dir.path().into()),
        data_home: Some(dir.path().into()),
        ..Env::default()
    };
    let cfg = BrainConfig::load(None, &env).unwrap();
    let providers = provider_source(&cfg, Arc::new(MemorySecretStore::default()));
    let service = start(&rig, rig.parts(&hwd), providers);

    let answer = ask(&service.socket, START).await;
    assert_eq!(answer, BrainResponseBody::Ok(BrainResponse::Done));

    let now = status_until(&service.socket, |s| s.waiting.is_some()).await;
    assert_eq!(now.waiting, Some(WaitReason::NoApiKey));
    assert_eq!(now.stage, Stage::Waiting);
    assert_eq!(now.goal, Some(Goal::CoolQuiet));

    let answer = ask(&service.socket, BrainRequest::Stop).await;
    assert_eq!(answer, BrainResponseBody::Ok(BrainResponse::Done));
    status_until(&service.socket, |s| s.stage == Stage::Stopped).await;
    service.end().await.unwrap();
}

#[tokio::test]
async fn version_mismatch_rejected() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());

    // Another version may carry requests this one does not know.
    let line = br#"{"v":2,"id":9,"req":{"type":"from_the_future"}}"#;
    let answer = send_line(&service.socket, line).await;

    assert_eq!(answer.id, Some(9));
    assert_eq!(
        answer.result,
        BrainResponseBody::Err(BrainError::VersionMismatch {
            expected: BRAIN_IPC_VERSION
        })
    );
    service.end().await.unwrap();
}

#[tokio::test]
async fn malformed_requests_are_answered_as_such() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());

    for (line, id) in [
        (&b"not json"[..], None),
        (br#"{"v":1,"id":3,"req":{"type":"nonsense"}}"#, Some(3)),
    ] {
        let answer = send_line(&service.socket, line).await;
        assert_eq!(answer.id, id);
        assert!(
            matches!(
                answer.result,
                BrainResponseBody::Err(BrainError::Malformed { .. })
            ),
            "{answer:?}"
        );
    }

    // A line that is too long is refused and the connection is closed.
    let mut stream = UnixStream::connect(&service.socket).await.unwrap();
    stream
        .write_all(&vec![b'x'; MAX_LINE_BYTES + 1])
        .await
        .unwrap();
    let mut answer = String::new();
    tokio::time::timeout(LIMIT, stream.read_to_string(&mut answer))
        .await
        .expect("the connection closes")
        .unwrap();
    let answer: BrainResponseEnvelope = serde_json::from_str(&answer).unwrap();
    assert!(
        matches!(
            answer.result,
            BrainResponseBody::Err(BrainError::Malformed { .. })
        ),
        "{answer:?}"
    );
    service.end().await.unwrap();
}

/// An [`EndlessBench`] that takes a while to read the kernel log, as the
/// judging of a trial may.
struct SlowToJudge {
    run: EndlessBench,
    beats: Arc<CountingHwd>,
    /// Heartbeats sent while the log was being read after the cancel.
    during_judging: Arc<AtomicUsize>,
}

impl TestBench for SlowToJudge {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        self.run.run(run, cancel)
    }

    fn errors_since<'a>(
        &'a mut self,
        _since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async move {
            if self.run.cancelled.lock().unwrap().is_some() {
                let before = self.beats.count("heartbeat");
                tokio::time::sleep(SOME_BEATS).await;
                self.during_judging
                    .store(self.beats.count("heartbeat") - before, Ordering::SeqCst);
            }
            Ok(Vec::new())
        })
    }
}

#[tokio::test]
async fn shutdown_judges_and_reverts_before_the_socket_goes() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let calls = counting(&hwd);
    let started = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(Mutex::new(None));
    let during_judging = Arc::new(AtomicUsize::new(0));
    let bench = SlowToJudge {
        run: EndlessBench {
            started: started.clone(),
            cancelled: cancelled.clone(),
        },
        beats: calls.clone(),
        during_judging: during_judging.clone(),
    };
    let service = start(
        &rig,
        Parts {
            hwd: calls.clone(),
            bench: Box::new(bench),
            ..rig.parts(&hwd)
        },
        rig.providers(),
    );
    let socket = service.socket.clone();
    let socket_at_revert = Arc::new(Mutex::new(None));
    let (seen, path) = (socket_at_revert.clone(), socket.clone());
    calls.on_call(
        "revert",
        Box::new(move || *seen.lock().unwrap() = Some(path.exists())),
    );
    tokio::time::timeout(LIMIT, async {
        while !started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the trial runs");
    assert!(hwd.hwd.lock().await.status().candidate_active);
    // A client that stays connected must not keep the service alive.
    let idle_client = UnixStream::connect(&socket).await.unwrap();
    status(&socket).await;

    service.end().await.unwrap();

    assert_eq!(*cancelled.lock().unwrap(), Some(Interrupt::Stopped));
    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(rig.session().trial.unwrap().applied_ms, None);
    // Shutting down is not stopping: the next run carries on.
    assert!(!rig.session().user_stopped);
    assert_eq!(*socket_at_revert.lock().unwrap(), Some(true));
    assert!(!socket.exists());
    assert!(during_judging.load(Ordering::SeqCst) > 0);
    let beats = calls.count("heartbeat");
    tokio::time::sleep(SOME_BEATS).await;
    assert_eq!(calls.count("heartbeat"), beats);
    drop(idle_client);
}

#[tokio::test]
async fn heartbeat_stops_when_executor_ends() {
    for panics in [false, true] {
        let (_rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
        let calls = counting(&hwd);
        let heartbeat = spawn_heartbeat(calls.clone() as Arc<dyn HwdClient>, HEARTBEAT);
        let (release, held) = oneshot::channel::<()>();
        let executor = tokio::spawn(async move {
            let _ = held.await;
            assert!(!panics, "made to panic");
        });
        let supervised = tokio::spawn(with_heartbeat(executor, heartbeat));
        tokio::time::sleep(SOME_BEATS).await;
        assert!(calls.count("heartbeat") > 1);

        release.send(()).unwrap();
        let ended = supervised.await.unwrap();

        assert_eq!(ended.is_err(), panics);
        let beats = calls.count("heartbeat");
        tokio::time::sleep(SOME_BEATS).await;
        assert_eq!(calls.count("heartbeat"), beats);
    }
}

/// A bench that takes the service down the way a bug would.
struct PanickingBench;

impl TestBench for PanickingBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(async move {
            assert!(run.duration.is_zero(), "made to panic");
            Ok(clean_observation(run))
        })
    }

    fn errors_since<'a>(
        &'a mut self,
        _since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[tokio::test]
async fn a_dead_executor_ends_the_service() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(
        &rig,
        Parts {
            bench: Box::new(PanickingBench),
            ..rig.parts(&hwd)
        },
        rig.providers(),
    );
    let socket = service.socket.clone();
    ask(&socket, START).await;

    let ended = tokio::time::timeout(LIMIT, service.task)
        .await
        .expect("the service ends")
        .unwrap();

    assert!(ended.is_err());
    assert!(!socket.exists());
}

#[test]
fn example_brain_config_parses() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let cfg = BrainConfig::load(Some(&examples.join("brain-sim.toml")), &Env::default()).unwrap();
    assert_eq!(cfg.hwd_socket, Path::new("/tmp/aituner-sim/hwd.sock"));
    assert_eq!(cfg.socket, Path::new("/tmp/aituner-sim/brain.sock"));
    assert_eq!(cfg.data_dir, Path::new("/tmp/aituner-sim/brain"));
    assert_eq!(cfg.platform, aituner_brain::PlatformSelect::None);
    assert_eq!(cfg.model, "openrouter/auto");
    let daemon = std::fs::read_to_string(examples.join("hwd-sim.toml")).unwrap();
    assert!(daemon.contains(r#"socket_path = "/tmp/aituner-sim/hwd.sock""#));
}
