//! The service: its socket, the heartbeat and how it ends.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::testing::FakeProvider;
use aituner_ai::{BoxFuture, TrialOutcome};
use aituner_brain::{
    BenchError, BenchRun, BrainConfig, CancelToken, Env, Executor, HwdClient, Interrupt,
    MAX_LINE_BYTES, Observation, PaceSetting, ProviderSource, SHUTDOWN_DEADLINE, Service,
    SocketHwdClient, TestBench, bind, provider_source, run_service, spawn_heartbeat,
    with_heartbeat,
};
use aituner_platform::{KernelError, MemorySecretStore};
use aituner_schema::{
    BRAIN_IPC_VERSION, BrainError, BrainRequest, BrainRequestEnvelope, BrainResponse,
    BrainResponseBody, BrainResponseEnvelope, BrainStatus, ConsultPace, Goal, Stage, TestMode,
    WaitReason,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::executor::{C0, EndlessBench, Parts, Rig, good_model};
use crate::support::{CountingHwd, SimHwd, SimHwdOptions, clean_observation, start_sim_hwd};
use crate::testnow::deferred_of_minus_five;
use crate::trial::{consulting, goal_set, with_trial};
use crate::untested::{World, idle};

const LIMIT: Duration = Duration::from_secs(20);
const HEARTBEAT: Duration = Duration::from_millis(10);
/// Long enough for several heartbeats.
const SOME_BEATS: Duration = Duration::from_millis(150);

/// A running service and the way to tell it to end.
pub(crate) struct Running {
    pub(crate) socket: PathBuf,
    stops: mpsc::Sender<()>,
    task: JoinHandle<Result<(), String>>,
}

impl Running {
    pub(crate) async fn end(self) -> Result<(), String> {
        self.stops.send(()).await.expect("the service runs");
        tokio::time::timeout(LIMIT, self.task)
            .await
            .expect("the service ends")
            .expect("the service does not panic")
    }
}

fn start(rig: &Rig, parts: Parts, providers: ProviderSource) -> Running {
    start_with(rig, parts, providers, SHUTDOWN_DEADLINE)
}

fn start_with(
    rig: &Rig,
    parts: Parts,
    providers: ProviderSource,
    shutdown_deadline: Duration,
) -> Running {
    let hwd = parts.hwd.clone();
    let executor = rig.executor(parts, providers);
    serve(rig.dir.path(), executor, hwd, shutdown_deadline)
}

/// A service in `dir` around `executor`.
pub(crate) fn serve(
    dir: &Path,
    executor: Executor,
    hwd: Arc<dyn HwdClient>,
    shutdown_deadline: Duration,
) -> Running {
    let socket = dir.join("brain/brain.sock");
    let (listener, bound) = bind(&socket).unwrap();
    let service = Service {
        executor,
        hwd,
        heartbeat_interval: HEARTBEAT,
        listener,
        socket: bound,
        shutdown_deadline,
    };
    let (stops, told) = mpsc::channel(2);
    let task = tokio::spawn(run_service(service, told));
    Running {
        socket,
        stops,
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

pub(crate) async fn ask(socket: &Path, req: BrainRequest) -> BrainResponseBody {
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
        BrainResponseBody::Ok(BrainResponse::Status(status)) => *status,
        other => panic!("{other:?}"),
    }
}

pub(crate) async fn status_until(
    socket: &Path,
    pred: impl Fn(&BrainStatus) -> bool,
) -> BrainStatus {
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
    let line = br#"{"v":4,"id":1,"req":{"type":"get_status"}}"#;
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
async fn the_pace_is_set_over_the_socket_kept_and_shown() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());
    assert_eq!(
        status(&service.socket).await.consult_pace,
        ConsultPace::Gradual
    );

    let set = |pace| BrainRequest::SetConsultPace { pace };
    assert_eq!(
        ask(&service.socket, set(ConsultPace::Rare)).await,
        BrainResponseBody::Ok(BrainResponse::Done)
    );
    assert_eq!(
        status(&service.socket).await.consult_pace,
        ConsultPace::Rare
    );
    assert_eq!(rig.pace().current(), ConsultPace::Rare);
    // Kept in the data directory: a brain started later finds it.
    assert_eq!(
        PaceSetting::open(rig.dir.path()).current(),
        ConsultPace::Rare
    );
    service.end().await.unwrap();
}

#[tokio::test]
async fn a_pace_that_cannot_be_kept_is_an_error_and_the_old_pace_stays() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());
    let set = |pace| BrainRequest::SetConsultPace { pace };
    ask(&service.socket, set(ConsultPace::Frequent)).await;

    // The file cannot be replaced: a directory sits where it would go.
    let file = rig.dir.path().join("consult_pace");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let answer = ask(&service.socket, set(ConsultPace::Rare)).await;
    let BrainResponseBody::Err(BrainError::Internal { message }) = answer else {
        panic!("{answer:?}");
    };
    assert!(message.contains("consult_pace"), "{message}");
    assert_eq!(rig.pace().current(), ConsultPace::Frequent);
    assert_eq!(
        status(&service.socket).await.consult_pace,
        ConsultPace::Frequent
    );
    service.end().await.unwrap();
}

#[tokio::test]
async fn test_now_is_refused_when_nothing_waits_and_taken_up_when_a_trial_waits() {
    // Nothing waits to be tested: a clear error, and nothing is done.
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());
    let answer = ask(&service.socket, BrainRequest::TestNow).await;
    assert_eq!(answer, BrainResponseBody::Err(BrainError::NothingToTest));
    assert!(!status(&service.socket).await.trial_waits);
    service.end().await.unwrap();

    // A trial that was put off waits for use, whatever else the status says.
    let mut w = World::new(consulting(Vec::new()), deferred_of_minus_five).await;
    let parts = w.parts(Some(idle()));
    let service = start(&w.rig, parts, w.rig.providers());
    let waiting = status_until(&service.socket, |s| s.trial_waits && s.waiting.is_some()).await;
    assert_eq!(waiting.waiting, Some(WaitReason::TrialNeedsUse));
    let answer = ask(&service.socket, BrainRequest::TestNow).await;
    assert_eq!(answer, BrainResponseBody::Ok(BrainResponse::Done));
    let wait = async {
        while !w.outcomes().iter().any(|(_, o)| *o == TrialOutcome::Passed) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT, wait)
        .await
        .expect("the trial passed");
    assert_eq!(w.bench.runs(true).len(), 1);
    // It no longer waits, and a second request is refused.
    status_until(&service.socket, |s| !s.trial_waits).await;
    let answer = ask(&service.socket, BrainRequest::TestNow).await;
    assert_eq!(answer, BrainResponseBody::Err(BrainError::NothingToTest));
    service.end().await.unwrap();
}

#[tokio::test]
async fn test_now_is_refused_while_stopped_even_if_a_trial_is_deferred() {
    let mut w = World::new(consulting(Vec::new()), |seq| aituner_brain::Session {
        user_stopped: true,
        ..deferred_of_minus_five(seq)
    })
    .await;
    let parts = w.parts(Some(idle()));
    let service = start(&w.rig, parts, w.rig.providers());
    let now = status(&service.socket).await;
    assert_eq!(now.stage, Stage::Stopped);
    assert!(!now.trial_waits);
    let answer = ask(&service.socket, BrainRequest::TestNow).await;
    assert_eq!(answer, BrainResponseBody::Err(BrainError::NothingToTest));
    assert!(w.bench.runs(true).is_empty());

    // A stop of a running brain says the same from then on.
    let answer = ask(&service.socket, START).await;
    assert_eq!(answer, BrainResponseBody::Ok(BrainResponse::Done));
    status_until(&service.socket, |s| s.trial_waits && s.waiting.is_some()).await;
    ask(&service.socket, BrainRequest::Stop).await;
    let stopped = status_until(&service.socket, |s| s.stage == Stage::Stopped).await;
    assert!(!stopped.trial_waits);
    let answer = ask(&service.socket, BrainRequest::TestNow).await;
    assert_eq!(answer, BrainResponseBody::Err(BrainError::NothingToTest));
    service.end().await.unwrap();
}

#[tokio::test]
async fn version_mismatch_rejected() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());

    // Another version may carry requests this one does not know.
    let line = br#"{"v":5,"id":9,"req":{"type":"from_the_future"}}"#;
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
        (br#"{"v":4,"id":3,"req":{"type":"nonsense"}}"#, Some(3)),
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

    let mut service = service;
    let ended = tokio::time::timeout(LIMIT, &mut service.task)
        .await
        .expect("the service ends")
        .unwrap();

    assert!(ended.is_err());
    assert!(!socket.exists());
}

/// A bench whose reading of the kernel log never returns once the run was
/// cancelled.
struct StuckJudging(EndlessBench);

impl TestBench for StuckJudging {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        self.0.run(run, cancel)
    }

    fn errors_since<'a>(
        &'a mut self,
        _since_unix_ms: u64,
    ) -> BoxFuture<'a, Result<Vec<KernelError>, BenchError>> {
        Box::pin(async move {
            if self.0.cancelled.lock().unwrap().is_some() {
                std::future::pending::<()>().await;
            }
            Ok(Vec::new())
        })
    }
}

/// A service in the middle of a trial it will never finish judging.
struct Stuck {
    // Keeps the history, the daemon's directory and the daemon.
    _rig: Rig,
    _daemon_dir: tempfile::TempDir,
    hwd: SimHwd,
    calls: Arc<CountingHwd>,
    service: Running,
}

async fn stuck(shutdown_deadline: Duration) -> Stuck {
    let (rig, _unused) = Rig::new(FakeProvider::responder(good_model)).await;
    let daemon_dir = tempfile::tempdir().unwrap();
    let hwd = start_sim_hwd(
        daemon_dir.path(),
        SimHwdOptions {
            heartbeat_timeout_s: 1,
            ..SimHwdOptions::default()
        },
    )
    .await;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&with_trial(seq, &[(C0, -5)]))
        .unwrap();
    let calls = counting(&hwd);
    let started = Arc::new(AtomicBool::new(false));
    let bench = StuckJudging(EndlessBench {
        started: started.clone(),
        cancelled: Arc::default(),
    });
    let parts = Parts {
        hwd: calls.clone(),
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    };
    let service = start_with(&rig, parts, rig.providers(), shutdown_deadline);
    tokio::time::timeout(LIMIT, async {
        while !started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the trial runs");
    Stuck {
        _rig: rig,
        _daemon_dir: daemon_dir,
        hwd,
        calls,
        service,
    }
}

/// The service gave up: it said so, its socket is gone and, with no more
/// heartbeats, the daemon takes the candidate off.
async fn assert_gave_up(stuck: Stuck, ended: Result<(), String>) {
    let error = ended.unwrap_err();
    assert!(error.contains("candidate"), "{error}");
    assert!(!stuck.service.socket.exists());
    let beats = stuck.calls.count("heartbeat");
    tokio::time::timeout(LIMIT, async {
        while stuck.hwd.hwd.lock().await.status().candidate_active {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the daemon takes the candidate off");
    assert_eq!(stuck.calls.count("heartbeat"), beats);
}

#[tokio::test]
async fn shutdown_gives_up_at_its_deadline() {
    let mut stuck = stuck(Duration::from_millis(300)).await;
    stuck.service.stops.send(()).await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), &mut stuck.service.task)
        .await
        .expect("the service ends at its deadline")
        .unwrap();
    assert_gave_up(stuck, ended).await;
}

#[tokio::test]
async fn a_second_signal_ends_the_service_at_once() {
    let mut stuck = stuck(Duration::from_secs(600)).await;
    stuck.service.stops.send(()).await.unwrap();
    let early = tokio::time::timeout(SOME_BEATS, &mut stuck.service.task).await;
    assert!(
        early.is_err(),
        "one signal waits for the executor: {early:?}"
    );

    stuck.service.stops.send(()).await.unwrap();

    let ended = tokio::time::timeout(Duration::from_secs(5), &mut stuck.service.task)
        .await
        .expect("the service ends at once")
        .unwrap();
    assert_gave_up(stuck, ended).await;
}

/// Whatever replaced the socket while the service was ending is not its own.
#[tokio::test]
async fn shutdown_leaves_a_socket_it_did_not_make() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let service = start(&rig, rig.parts(&hwd), rig.providers());
    let socket = service.socket.clone();
    status(&socket).await;
    std::fs::remove_file(&socket).unwrap();
    let _theirs = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    service.end().await.unwrap();

    assert!(socket.exists());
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
