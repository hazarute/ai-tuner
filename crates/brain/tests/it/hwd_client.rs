//! The brain's socket client against an in-process daemon, and against
//! hand-written answers for the ways a daemon can misbehave.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::support::{SimHwd, SimHwdOptions, restart_sim_hwd, start_sim_hwd};
use aituner_brain::{HwdClient, HwdError, SocketHwdClient, spawn_heartbeat};
use aituner_schema::{ApiError, Event, EventKind, Goal, IPC_VERSION, KnobChange, KnobId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

const C3: &str = "cpu.co.core3";
/// Longer than the short heartbeat timeout plus one watchdog poll.
const PAST_HEARTBEAT_TIMEOUT: Duration = Duration::from_millis(3500);

fn knob() -> KnobId {
    C3.parse().unwrap()
}

fn change(value: i32) -> Vec<KnobChange> {
    vec![KnobChange {
        knob: knob(),
        value,
    }]
}

async fn current(client: &SocketHwdClient) -> i32 {
    let knobs = client.knobs().await.unwrap();
    knobs
        .iter()
        .find(|k| k.spec.id == knob())
        .expect("the knob is listed")
        .current
}

fn has(events: &[Event], wanted: impl Fn(&EventKind) -> bool) -> bool {
    events.iter().any(|e| wanted(&e.kind))
}

#[tokio::test]
async fn hello_and_knobs_over_socket() {
    let dir = tempfile::tempdir().unwrap();
    let d = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    let client = SocketHwdClient::new(&d.socket);

    let hello = client.hello().await.unwrap();
    assert_eq!(hello.version, IPC_VERSION);
    assert!(!hello.daemon_version.is_empty());

    assert_eq!(current(&client).await, 0);
    assert!(!client.telemetry().await.unwrap().is_empty());
    let status = client.status().await.unwrap();
    assert_eq!(status.hardware_id, d.hwd.lock().await.status().hardware_id);
}

#[tokio::test]
async fn owned_candidate_socket_rejects_replaced_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let d = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    let client = SocketHwdClient::new(&d.socket);
    client.set_goal(Goal::CoolPerformance).await.unwrap();
    let id = client
        .apply_owned_candidate(change(-5), client.knobs().await.unwrap())
        .await
        .unwrap();
    client.revert().await.unwrap();
    client.apply_candidate(change(-5)).await.unwrap();
    assert!(matches!(
        client.promote_owned(id).await,
        Err(HwdError::Api(ApiError::StateChanged))
    ));
    assert!(client.status().await.unwrap().candidate_active);
}

#[tokio::test]
async fn canceling_a_reservation_prevents_a_late_apply() {
    let dir = tempfile::tempdir().unwrap();
    let d = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    let client = SocketHwdClient::new(&d.socket);
    client.set_goal(Goal::CoolPerformance).await.unwrap();
    let expected = client.knobs().await.unwrap();
    let id = client.reserve_candidate().await.unwrap();
    client.revert_owned(id.clone()).await.unwrap();

    assert!(matches!(
        client
            .apply_reserved_candidate(id, change(-5), expected)
            .await,
        Err(HwdError::Api(ApiError::StateChanged))
    ));
    assert!(!client.status().await.unwrap().candidate_active);
    assert_eq!(current(&client).await, 0);
}

#[tokio::test]
async fn apply_promote_revert_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let d = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    let client = SocketHwdClient::new(&d.socket);
    client.set_goal(Goal::CoolPerformance).await.unwrap();

    client.apply_candidate(change(-5)).await.unwrap();
    assert!(client.status().await.unwrap().candidate_active);
    assert_eq!(d.sim.value(&knob()), -5);
    client.promote().await.unwrap();
    assert!(!client.status().await.unwrap().candidate_active);

    client.apply_candidate(change(-10)).await.unwrap();
    client.revert().await.unwrap();
    assert_eq!(current(&client).await, -5);

    client.apply_candidate(change(-10)).await.unwrap();
    client.mark_failed("load error".into()).await.unwrap();
    assert!(!client.status().await.unwrap().candidate_active);
    assert_eq!(d.sim.value(&knob()), -5);

    let events = client.events_since(0).await.unwrap();
    assert!(has(&events, |k| matches!(
        k,
        EventKind::CandidatePromoted { .. }
    )));
    let last = events.last().unwrap().seq;
    assert!(client.events_since(last).await.unwrap().is_empty());
}

#[tokio::test]
async fn api_error_is_typed() {
    let dir = tempfile::tempdir().unwrap();
    let d = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    let client = SocketHwdClient::new(&d.socket);
    client.set_goal(Goal::CoolPerformance).await.unwrap();

    let result = client.apply_candidate(change(-41)).await;

    assert!(
        matches!(result, Err(HwdError::Api(ApiError::KnobRejected { .. }))),
        "{result:?}"
    );
}

#[tokio::test]
async fn missing_socket_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let client = SocketHwdClient::new(dir.path().join("absent.sock"));

    let result = client.hello().await;

    assert!(
        matches!(result, Err(HwdError::Unavailable(_))),
        "{result:?}"
    );
}

/// A daemon with a short heartbeat timeout and an active candidate.
async fn short_timeout_candidate(dir: &Path) -> (SimHwd, Arc<SocketHwdClient>) {
    let opts = SimHwdOptions {
        heartbeat_timeout_s: 2,
        ..SimHwdOptions::default()
    };
    let d = start_sim_hwd(dir, opts).await;
    let client = Arc::new(SocketHwdClient::new(&d.socket));
    client.set_goal(Goal::CoolPerformance).await.unwrap();
    client.apply_candidate(change(-5)).await.unwrap();
    (d, client)
}

#[tokio::test]
async fn heartbeat_task_keeps_candidate_alive() {
    let dir = tempfile::tempdir().unwrap();
    let (d, client) = short_timeout_candidate(dir.path()).await;
    let beat = spawn_heartbeat(client.clone(), Duration::from_millis(500));

    tokio::time::sleep(PAST_HEARTBEAT_TIMEOUT).await;

    assert!(client.status().await.unwrap().candidate_active);
    assert_eq!(d.sim.value(&knob()), -5);
    beat.abort();
}

#[tokio::test]
async fn no_heartbeat_loses_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let (d, client) = short_timeout_candidate(dir.path()).await;

    tokio::time::sleep(PAST_HEARTBEAT_TIMEOUT).await;

    assert!(!client.status().await.unwrap().candidate_active);
    assert_eq!(d.sim.value(&knob()), 0);
    let events = client.events_since(0).await.unwrap();
    assert!(has(&events, |k| matches!(k, EventKind::HeartbeatLost)));
}

#[tokio::test]
async fn restart_after_unclean_stop_reports_crash() {
    let dir = tempfile::tempdir().unwrap();
    let d = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    let client = SocketHwdClient::new(&d.socket);
    client.set_goal(Goal::CoolPerformance).await.unwrap();
    client.apply_candidate(change(-5)).await.unwrap();

    let d = restart_sim_hwd(d, dir.path(), SimHwdOptions::default()).await;

    let client = SocketHwdClient::new(&d.socket);
    let events = client.events_since(0).await.unwrap();
    assert!(
        has(&events, |k| matches!(k, EventKind::CandidateCrashed { .. })),
        "{events:?}"
    );
    assert!(!client.status().await.unwrap().candidate_active);
    assert_eq!(d.sim.value(&knob()), 0);
}

/// Answers every connection with `reply`, then closes it, counting the
/// requests.
fn scripted_daemon(path: &Path, reply: &'static str) -> Arc<AtomicUsize> {
    let listener = UnixListener::bind(path).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            seen.fetch_add(1, Ordering::SeqCst);
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    count
}

/// The result of the first request of a new client, which has id 1.
async fn hello_answered_with(reply: &'static str) -> HwdError {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hwd.sock");
    scripted_daemon(&path, reply);
    SocketHwdClient::new(path)
        .hello()
        .await
        .expect_err("the answer is not acceptable")
}

#[tokio::test]
async fn incomplete_answer_is_unavailable() {
    for reply in ["", r#"{"v":2,"id":1,"ok":{"type":"done"}}"#] {
        let error = hello_answered_with(reply).await;
        assert!(matches!(error, HwdError::Unavailable(_)), "{error:?}");
    }
}

#[tokio::test]
async fn unacceptable_answer_is_protocol_error() {
    for reply in [
        "not json\n",
        "{\"v\":1,\"id\":1,\"ok\":{\"type\":\"hello\",\"version\":1,\"daemon_version\":\"x\"}}\n",
        "{\"v\":2,\"id\":9,\"ok\":{\"type\":\"hello\",\"version\":2,\"daemon_version\":\"x\"}}\n",
        "{\"v\":2,\"id\":null,\"ok\":{\"type\":\"hello\",\"version\":2,\"daemon_version\":\"x\"}}\n",
        "{\"v\":2,\"id\":1,\"ok\":{\"type\":\"done\"}}\n",
    ] {
        let error = hello_answered_with(reply).await;
        assert!(matches!(error, HwdError::Protocol(_)), "{reply}: {error:?}");
    }
}

/// A daemon of another protocol version may answer with things this brain
/// cannot read; the version is what the user needs to hear about.
#[tokio::test]
async fn answer_of_another_version_gives_the_version_error() {
    for (reply, shown) in [
        (
            "{\"v\":3,\"id\":1,\"ok\":{\"type\":\"events\",\"events\":[{\"seq\":1,\"at_unix_ms\":0,\"type\":\"from_the_future\"}]}}\n",
            "protocol version 3, expected 2",
        ),
        (
            "{\"v\":1,\"id\":1,\"err\":{\"code\":\"version_mismatch\",\"expected\":1}}\n",
            "protocol version 1, expected 2",
        ),
        (
            "{\"v\":3,\"id\":1,\"ok\":{\"type\":\"a_response_from_the_future\"}}\n",
            "protocol version 3, expected 2",
        ),
    ] {
        let error = hello_answered_with(reply).await;
        assert!(
            matches!(&error, HwdError::Protocol(m) if m.contains(shown)),
            "{reply}: {error:?}"
        );
    }
}

/// The daemon cannot echo the id of a request it did not parse.
#[tokio::test]
async fn error_without_id_is_api_error() {
    let error = hello_answered_with(
        "{\"v\":2,\"id\":null,\"err\":{\"code\":\"line_too_long\",\"max_bytes\":8}}\n",
    )
    .await;
    assert!(
        matches!(error, HwdError::Api(ApiError::LineTooLong { max_bytes: 8 })),
        "{error:?}"
    );
}

#[tokio::test]
async fn heartbeat_task_survives_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hwd.sock");
    let count = scripted_daemon(&path, "not json\n");
    let beat = spawn_heartbeat(
        Arc::new(SocketHwdClient::new(path)),
        Duration::from_millis(10),
    );

    let third = async {
        while count.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), third)
        .await
        .expect("heartbeats go on after a failed one");
    assert!(!beat.is_finished());
    beat.abort();
}
