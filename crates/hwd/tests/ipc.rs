//! The hwd socket server, driven over a real Unix socket in a temp dir.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aituner_hw_api::{HwError, HwModule};
use aituner_hw_sim::{SimConfig, SimHandle, build};
use aituner_hwd::config::HwdConfig;
use aituner_hwd::core::Hwd;
use aituner_hwd::server::{Shared, bind, handle, run_watchdog, serve};
use aituner_platform::{NoKernelLog, PlatformError, WatchdogControl, WatchdogStatus};
use aituner_schema::{Goal, KnobId, KnobSpec, Request, Response, Sample, ThermalLimit};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::timeout;

const C3: &str = "cpu.co.core3";
/// Upper bound for any single wait, so a broken server fails instead of hanging.
const WAIT: Duration = Duration::from_secs(10);

struct Fixture {
    _dir: TempDir,
    path: PathBuf,
    hwd: Shared,
    sim: SimHandle,
}

fn config(dir: &TempDir, max_line_bytes: usize) -> HwdConfig {
    HwdConfig {
        socket_path: dir.path().join("hwd.sock"),
        state_dir: dir.path().join("state"),
        max_line_bytes,
        ..HwdConfig::default()
    }
}

fn start_hwd(cfg: &HwdConfig) -> (Shared, SimHandle) {
    let (modules, sim) = build(&SimConfig::default());
    let hwd = Hwd::start(cfg, modules, &NoKernelLog, Instant::now()).expect("hwd starts");
    (Arc::new(tokio::sync::Mutex::new(hwd)), sim)
}

async fn serve_with(max_line_bytes: usize) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir, max_line_bytes);
    let (hwd, sim) = start_hwd(&cfg);
    let listener = bind(&cfg.socket_path, 0o660).expect("socket binds");
    tokio::spawn(serve(listener, hwd.clone(), None, max_line_bytes));
    Fixture {
        path: cfg.socket_path.clone(),
        _dir: dir,
        hwd,
        sim,
    }
}

async fn serve_default() -> Fixture {
    serve_with(65536).await
}

struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Client {
    async fn connect(path: &Path) -> Client {
        let stream = timeout(WAIT, UnixStream::connect(path))
            .await
            .expect("connect in time")
            .expect("connects");
        let (r, w) = stream.into_split();
        Client {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
        }
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write");
    }

    /// Reads one response line; `None` at end of stream.
    async fn read_line(&mut self) -> Option<Value> {
        let mut line = String::new();
        let n = timeout(WAIT, self.reader.read_line(&mut line))
            .await
            .expect("response in time")
            .expect("read");
        if n == 0 {
            return None;
        }
        assert!(
            line.ends_with('\n'),
            "response not newline-terminated: {line}"
        );
        Some(serde_json::from_str(&line).expect("response is JSON"))
    }

    async fn raw(&mut self, line: &str) -> Value {
        self.send_raw(format!("{line}\n").as_bytes()).await;
        self.read_line().await.expect("a response")
    }

    /// Sends `req` in a current-version envelope and returns the response, checking the
    /// id is echoed.
    async fn call(&mut self, req: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let resp = self
            .raw(&json!({"v": 3, "id": id, "req": req}).to_string())
            .await;
        assert_eq!(resp["v"], 3, "{resp}");
        assert_eq!(resp["id"], id, "{resp}");
        resp
    }

    /// Like `call`, but the request must succeed; returns the `ok` body.
    async fn ok(&mut self, req: Value) -> Value {
        let resp = self.call(req.clone()).await;
        assert!(resp.get("err").is_none(), "{req} failed: {resp}");
        resp["ok"].clone()
    }
}

fn apply(knob: &str, value: Value) -> Value {
    json!({"type": "apply_candidate", "changes": [{"knob": knob, "value": value}]})
}

fn set_goal(goal: &str) -> Value {
    json!({"type": "set_goal", "goal": goal})
}

fn knob_current(knobs: &Value, id: &str) -> i64 {
    knobs["knobs"]
        .as_array()
        .expect("knob list")
        .iter()
        .find(|k| k["spec"]["id"] == id)
        .unwrap_or_else(|| panic!("no knob {id} in {knobs}"))["current"]
        .as_i64()
        .unwrap()
}

fn guard_snapshot(knobs: &Value) -> Vec<Value> {
    knobs["knobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| {
            json!([
                k["spec"]["id"],
                k["factory"],
                k["current"],
                k["lkg"],
                k["effective_min"],
                k["effective_max"],
                k["spec"]["stable_direction"]
            ])
        })
        .collect()
}

#[tokio::test]
async fn automatic_candidate_rejects_intervening_manual_change() {
    let f = serve_default().await;
    let mut brain = Client::connect(&f.path).await;
    let mut manual = Client::connect(&f.path).await;
    brain.ok(set_goal("cool_quiet")).await;
    manual.ok(apply(C3, json!(-5))).await;
    manual.ok(apply(C3, json!(-10))).await;
    let snapshot = brain.ok(json!({"type": "list_knobs"})).await;
    manual.ok(apply(C3, json!(0))).await;
    let response = brain
        .call(json!({
            "type": "apply_candidate_if_unchanged",
            "changes": [{"knob": C3, "value": -5}],
            "expected": guard_snapshot(&snapshot)
        }))
        .await;
    assert_eq!(response["err"]["code"], "state_changed", "{response}");
    let current = brain.ok(json!({"type": "list_knobs"})).await;
    assert_eq!(knob_current(&current, C3), 0);
}

#[tokio::test]
async fn automatic_boost_rejects_intervening_manual_decrease() {
    const BOOST: &str = "cpu.boost_override_mhz";
    let f = serve_default().await;
    let mut brain = Client::connect(&f.path).await;
    let mut manual = Client::connect(&f.path).await;
    brain.ok(set_goal("highest_performance")).await;
    manual.ok(apply(BOOST, json!(25))).await;
    manual.ok(json!({"type": "promote_candidate"})).await;
    let snapshot = brain.ok(json!({"type": "list_knobs"})).await;
    manual.ok(apply(BOOST, json!(0))).await;
    let response = brain
        .call(json!({
            "type": "apply_candidate_if_unchanged",
            "changes": [{"knob": BOOST, "value": 25}],
            "expected": guard_snapshot(&snapshot)
        }))
        .await;
    assert_eq!(response["err"]["code"], "state_changed", "{response}");
    let current = brain.ok(json!({"type": "list_knobs"})).await;
    assert_eq!(knob_current(&current, BOOST), 0);
}

#[tokio::test]
async fn reset_guarded_goal_change_passes_a_candidate_and_lowers_what_was_raised() {
    const BOOST: &str = "cpu.boost_override_mhz";
    let f = serve_default().await;
    let mut brain = Client::connect(&f.path).await;
    let mut manual = Client::connect(&f.path).await;
    brain.ok(set_goal("highest_performance")).await;
    manual.ok(apply(BOOST, json!(25))).await;
    manual.ok(json!({"type": "promote_candidate"})).await;
    manual.ok(apply(C3, json!(-5))).await;
    // Left out of the status until the first factory reset.
    let status = brain.ok(json!({"type": "get_status"})).await;
    let reset_id = json!(status["factory_reset_id"].as_str().unwrap_or_default());
    let guarded = |reset_id: &Value| {
        json!({
            "type": "set_goal_if_reset_unchanged",
            "goal": "cool_quiet",
            "factory_reset_id": reset_id
        })
    };

    let response = brain.call(guarded(&json!("another reset"))).await;
    assert_eq!(response["err"]["code"], "state_changed", "{response}");
    assert_eq!(f.sim.value(&BOOST.parse().unwrap()), 25);

    brain.ok(guarded(&reset_id)).await;
    let status = brain.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["goal"], "cool_quiet", "{status}");
    assert_eq!(status["candidate_active"], true, "{status}");
    assert_eq!(f.sim.value(&BOOST.parse().unwrap()), 0);
    assert_eq!(f.sim.value(&C3.parse().unwrap()), -5);
    // Also off the last-known-good setting, so no revert brings it back.
    manual.ok(json!({"type": "revert_to_lkg"})).await;
    assert_eq!(f.sim.value(&BOOST.parse().unwrap()), 0);

    // A factory reset the caller has not heard of still refuses it.
    manual.ok(json!({"type": "factory_reset"})).await;
    let response = brain.call(guarded(&reset_id)).await;
    assert_eq!(response["err"]["code"], "state_changed", "{response}");
}

#[tokio::test]
async fn hello_and_status() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;

    let hello = c.ok(json!({"type": "hello"})).await;
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["version"], 3);
    assert_eq!(hello["daemon_version"], env!("CARGO_PKG_VERSION"));

    let status = c.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["type"], "status");
    assert_eq!(status["hardware_id"], "sim-cpu:8c+sim-gpu");
}

#[tokio::test]
async fn apply_flow_over_socket() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;

    assert_eq!(c.ok(set_goal("cool_performance")).await["type"], "done");
    assert_eq!(c.ok(apply(C3, json!(-5))).await["type"], "done");

    let knobs = c.ok(json!({"type": "list_knobs"})).await;
    assert_eq!(knobs["type"], "knobs");
    assert_eq!(knob_current(&knobs, C3), -5);

    let status = c.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["candidate_active"], true);

    assert_eq!(c.ok(json!({"type": "heartbeat"})).await["type"], "done");
    assert_eq!(
        c.ok(json!({"type": "promote_candidate"})).await["type"],
        "done"
    );
    let events = c.ok(json!({"type": "get_events", "since_seq": 0})).await;
    assert_eq!(events["type"], "events");
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"candidate_applied"), "{kinds:?}");
    assert!(kinds.contains(&"candidate_promoted"), "{kinds:?}");
}

#[tokio::test]
async fn rejection_has_reason() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;

    c.ok(set_goal("cool_performance")).await;
    let resp = c.call(apply(C3, json!(-41))).await;
    assert_eq!(resp["err"]["code"], "knob_rejected", "{resp}");
    assert_eq!(resp["err"]["knob"], C3, "{resp}");
    assert_eq!(
        resp["err"]["rejection"]["reason"], "out_of_safe_range",
        "{resp}"
    );
}

#[tokio::test]
async fn non_integer_value_is_malformed() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;

    c.ok(set_goal("cool_performance")).await;
    let resp = c.call(apply(C3, json!(-20.5))).await;
    assert_eq!(resp["err"]["code"], "malformed", "{resp}");
    assert!(resp["err"]["message"].is_string(), "{resp}");

    let status = c.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["type"], "status");
    assert_eq!(status["candidate_active"], false);
}

#[tokio::test]
async fn malformed_line_keeps_connection() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;

    let resp = c.raw("{bozuk").await;
    assert_eq!(resp["v"], 3, "{resp}");
    assert!(resp["id"].is_null(), "{resp}");
    assert_eq!(resp["err"]["code"], "malformed", "{resp}");

    // Valid JSON that is not an envelope and has no usable id.
    let resp = c.raw(r#"{"id":"x","req":{"type":"hello"}}"#).await;
    assert!(resp["id"].is_null(), "{resp}");
    assert_eq!(resp["err"]["code"], "malformed", "{resp}");

    // A numeric id is echoed even when the request itself is unknown.
    let resp = c.raw(r#"{"v":3,"id":77,"req":{"type":"no_such"}}"#).await;
    assert_eq!(resp["id"], 77, "{resp}");
    assert_eq!(resp["err"]["code"], "malformed", "{resp}");

    let hello = c.ok(json!({"type": "hello"})).await;
    assert_eq!(hello["type"], "hello");
}

#[tokio::test]
async fn version_mismatch() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;

    let resp = c.raw(r#"{"v":4,"id":5,"req":{"type":"hello"}}"#).await;
    assert_eq!(resp["id"], 5, "{resp}");
    assert_eq!(resp["err"]["code"], "version_mismatch", "{resp}");
    assert_eq!(resp["err"]["expected"], 3, "{resp}");

    // A later protocol version may carry requests this one does not know.
    let resp = c
        .raw(r#"{"v":4,"id":6,"req":{"type":"from_the_future"}}"#)
        .await;
    assert_eq!(resp["id"], 6, "{resp}");
    assert_eq!(resp["err"]["code"], "version_mismatch", "{resp}");

    // The envelope may also arrive in array form `[v, id, req]`; the
    // version must be checked there too, before anything is executed.
    let resp = c.raw(r#"[4,7,{"type":"hello"}]"#).await;
    assert_eq!(resp["id"], 7, "{resp}");
    assert_eq!(resp["err"]["code"], "version_mismatch", "{resp}");
    assert_eq!(resp["err"]["expected"], 3, "{resp}");
    let resp = c.raw(r#"[4,8,{"type":"factory_reset"}]"#).await;
    assert_eq!(resp["id"], 8, "{resp}");
    assert_eq!(resp["err"]["code"], "version_mismatch", "{resp}");
    let status = c.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["stopped"], false, "v4 request was executed");

    // A current-version envelope in array form is accepted, like the object form.
    let resp = c.raw(r#"[3,9,{"type":"hello"}]"#).await;
    assert_eq!(resp["id"], 9, "{resp}");
    assert_eq!(resp["ok"]["type"], "hello", "{resp}");

    assert_eq!(c.ok(json!({"type": "hello"})).await["type"], "hello");
}

async fn assert_too_long_then_eof(path: &Path, line_len: usize) {
    let mut c = Client::connect(path).await;
    let mut line = vec![b'x'; line_len];
    line.push(b'\n');
    c.send_raw(&line).await;
    let resp = c.read_line().await.expect("a response");
    assert!(resp["id"].is_null(), "{resp}");
    assert_eq!(resp["err"]["code"], "line_too_long", "{resp}");
    assert_eq!(resp["err"]["max_bytes"], 1024, "{resp}");
    assert!(c.read_line().await.is_none(), "connection still open");
}

#[tokio::test]
async fn oversized_line_closes_connection() {
    let f = serve_with(1024).await;
    assert_too_long_then_eof(&f.path, 2000).await;
    // Larger than any read buffer, so unread bytes remain on the socket
    // when the server gives up on the line.
    assert_too_long_then_eof(&f.path, 100_000).await;

    // Exactly at the limit is still accepted.
    let mut c = Client::connect(&f.path).await;
    let base = json!({"v": 3, "id": 1, "req": {"type": "hello"}}).to_string();
    let padded = format!("{base}{}", " ".repeat(1024 - base.len()));
    assert_eq!(padded.len(), 1024);
    let resp = c.raw(&padded).await;
    assert_eq!(resp["ok"]["type"], "hello", "{resp}");

    // The server keeps serving other clients.
    let mut c = Client::connect(&f.path).await;
    assert_eq!(c.ok(json!({"type": "hello"})).await["type"], "hello");
}

#[tokio::test]
async fn last_line_without_newline_is_answered() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;
    c.send_raw(br#"{"v":3,"id":9,"req":{"type":"hello"}}"#)
        .await;
    c.writer.shutdown().await.unwrap();
    let resp = c.read_line().await.expect("a response");
    assert_eq!(resp["id"], 9, "{resp}");
    assert_eq!(resp["ok"]["type"], "hello", "{resp}");
    assert!(c.read_line().await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_concurrently() {
    let f = serve_default().await;
    let mut setup = Client::connect(&f.path).await;
    setup.ok(set_goal("cool_performance")).await;

    let path = f.path.clone();
    let reader = tokio::spawn(async move {
        let mut c = Client::connect(&path).await;
        for _ in 0..50 {
            let status = c.ok(json!({"type": "get_status"})).await;
            assert_eq!(status["type"], "status");
        }
    });
    let path = f.path.clone();
    let writer = tokio::spawn(async move {
        let mut c = Client::connect(&path).await;
        for _ in 0..10 {
            assert_eq!(c.ok(apply(C3, json!(-5))).await["type"], "done");
            assert_eq!(c.ok(json!({"type": "revert_to_lkg"})).await["type"], "done");
        }
    });
    reader.await.unwrap();
    writer.await.unwrap();

    let status = setup.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["candidate_active"], false);
    let c3: KnobId = C3.parse().unwrap();
    assert_eq!(f.sim.value(&c3), 0);
}

#[tokio::test]
async fn factory_reset_without_heartbeat() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;
    let c3: KnobId = C3.parse().unwrap();

    c.ok(set_goal("cool_performance")).await;
    c.ok(apply(C3, json!(-5))).await;
    c.ok(json!({"type": "promote_candidate"})).await;
    assert_eq!(f.sim.value(&c3), -5);

    assert_eq!(c.ok(json!({"type": "factory_reset"})).await["type"], "done");
    assert_eq!(f.sim.value(&c3), 0);
    let status = c.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["stopped"], true);
}

#[tokio::test]
async fn mark_failed_and_guard_errors_pass_through() {
    let f = serve_default().await;
    let mut c = Client::connect(&f.path).await;

    let resp = c
        .call(json!({"type": "mark_candidate_failed", "note": "froze"}))
        .await;
    assert_eq!(resp["err"]["code"], "no_candidate", "{resp}");
    let resp = c.call(json!({"type": "acknowledge_guard"})).await;
    assert_eq!(resp["err"]["code"], "guard_not_tripped", "{resp}");
    let resp = c.call(apply(C3, json!(-5))).await;
    assert_eq!(resp["err"]["code"], "no_goal", "{resp}");

    c.ok(set_goal("cool_performance")).await;
    c.ok(apply(C3, json!(-5))).await;
    let done = c
        .ok(json!({"type": "mark_candidate_failed", "note": "froze"}))
        .await;
    assert_eq!(done["type"], "done");
    let telemetry = c.ok(json!({"type": "read_telemetry"})).await;
    assert_eq!(telemetry["type"], "telemetry");
    assert!(!telemetry["samples"].as_array().unwrap().is_empty());
}

#[test]
fn handle_maps_requests() {
    let dir = tempfile::tempdir().unwrap();
    let (modules, _sim) = build(&SimConfig::default());
    let mut h = Hwd::start(&config(&dir, 65536), modules, &NoKernelLog, Instant::now()).unwrap();

    assert_eq!(
        handle(&mut h, Request::Hello),
        Ok(Response::Hello {
            version: 3,
            daemon_version: env!("CARGO_PKG_VERSION").into(),
        })
    );
    assert_eq!(
        handle(
            &mut h,
            Request::SetGoal {
                goal: Goal::CoolQuiet
            }
        ),
        Ok(Response::Done)
    );
    assert_eq!(h.status().goal, Some(Goal::CoolQuiet));
    assert_eq!(handle(&mut h, Request::Heartbeat), Ok(Response::Done));
    assert_eq!(
        handle(&mut h, Request::RevertToLkg),
        Err(aituner_schema::ApiError::NoCandidate)
    );
}

#[tokio::test]
async fn watchdog_ticks_core() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = HwdConfig {
        heartbeat_timeout_s: 0,
        ..config(&dir, 65536)
    };
    let (hwd, _sim) = start_hwd(&cfg);
    {
        let mut h = hwd.lock().await;
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(
            &[aituner_schema::KnobChange {
                knob: C3.parse().unwrap(),
                value: -5,
            }],
            Instant::now(),
        )
        .unwrap();
        assert!(h.status().candidate_active);
    }
    let task = tokio::spawn(run_watchdog(hwd.clone(), Duration::from_millis(10)));
    timeout(WAIT, async {
        while hwd.lock().await.status().candidate_active {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watchdog took the candidate back");
    task.abort();
}

#[tokio::test]
async fn bind_sets_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run").join("hwd.sock");

    // Parent directory is created.
    let listener = bind(&path, 0o660).expect("binds");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o660);
    drop(listener);

    // A stale socket left at the path is replaced.
    assert!(path.exists());
    let listener = bind(&path, 0o600).expect("binds over stale socket");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let _client = UnixStream::connect(&path).await.expect("accepts");
    drop(listener);
}

#[tokio::test]
async fn bind_refuses_non_socket() {
    let dir = tempfile::tempdir().unwrap();

    let file = dir.path().join("file.sock");
    std::fs::write(&file, b"keep me").unwrap();
    assert!(bind(&file, 0o660).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"keep me");

    let sub = dir.path().join("dir.sock");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("inner"), b"x").unwrap();
    assert!(bind(&sub, 0o660).is_err());
    assert!(sub.join("inner").exists());
}

#[tokio::test]
async fn client_eof_mid_session_does_not_stop_server() {
    let f = serve_default().await;
    {
        let mut c = Client::connect(&f.path).await;
        c.send_raw(b"{\"v\":3,").await;
        // Dropped with half a request on the wire.
    }
    let mut c = Client::connect(&f.path).await;
    assert_eq!(c.ok(json!({"type": "hello"})).await["type"], "hello");
    // The shared core is still usable.
    assert!(!f.hwd.lock().await.status().stopped);
}

/// Delegates to a simulated module, but panics in `telemetry` once armed.
struct PanicOnTelemetry {
    inner: Box<dyn HwModule>,
    armed: Arc<AtomicBool>,
}

impl HwModule for PanicOnTelemetry {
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
        self.inner.write_knob(id, value)
    }
    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        // Before delegating, so the simulator's own state is never left
        // mid-call.
        assert!(!self.armed.load(Ordering::SeqCst), "telemetry panic");
        self.inner.telemetry()
    }
    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        self.inner.thermal_limits()
    }
}

#[tokio::test]
async fn panicking_request_affects_only_its_connection() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir, 65536);
    let armed = Arc::new(AtomicBool::new(false));
    let (modules, _sim) = build(&SimConfig::default());
    let modules: Vec<Box<dyn HwModule>> = modules
        .into_iter()
        .map(|inner| {
            Box::new(PanicOnTelemetry {
                inner,
                armed: armed.clone(),
            }) as Box<dyn HwModule>
        })
        .collect();
    let hwd: Shared = Arc::new(tokio::sync::Mutex::new(
        Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).unwrap(),
    ));
    let listener = bind(&cfg.socket_path, 0o660).unwrap();
    tokio::spawn(serve(listener, hwd.clone(), None, 65536));

    let mut other = Client::connect(&cfg.socket_path).await;
    assert_eq!(other.ok(json!({"type": "hello"})).await["type"], "hello");

    armed.store(true, Ordering::SeqCst);
    let mut victim = Client::connect(&cfg.socket_path).await;
    victim
        .send_raw(b"{\"v\":3,\"id\":1,\"req\":{\"type\":\"read_telemetry\"}}\n")
        .await;
    assert!(victim.read_line().await.is_none(), "panicked task answered");
    armed.store(false, Ordering::SeqCst);

    let status = other.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["type"], "status");
    let mut fresh = Client::connect(&cfg.socket_path).await;
    assert_eq!(
        fresh.ok(json!({"type": "read_telemetry"})).await["type"],
        "telemetry"
    );
    assert!(!hwd.lock().await.status().stopped);
}

#[tokio::test]
async fn bind_refuses_live_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hwd.sock");
    let first = bind(&path, 0o660).expect("first bind");

    let err = bind(&path, 0o660).expect_err("second bind over a live socket");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse, "{err}");
    assert!(err.to_string().contains("already listening"), "{err}");

    // The first listener still owns the path and accepts.
    let (_client, accepted) = tokio::join!(UnixStream::connect(&path), first.accept());
    accepted.expect("first listener accepts");

    // Once it is gone, the stale socket is replaced.
    drop(first);
    let again = bind(&path, 0o660).expect("binds over stale socket");
    let (client, accepted) = tokio::join!(UnixStream::connect(&path), again.accept());
    client.expect("connects");
    accepted.expect("accepts");
}

/// A watchdog that only remembers the on/off choice; it can be slow.
struct FakeWatchdog {
    enabled: Mutex<bool>,
    delay: Duration,
    fail: bool,
}

impl FakeWatchdog {
    fn new(delay: Duration, fail: bool) -> Arc<FakeWatchdog> {
        Arc::new(FakeWatchdog {
            enabled: Mutex::new(false),
            delay,
            fail,
        })
    }

    fn snapshot(&self) -> WatchdogStatus {
        let enabled = *self.enabled.lock().unwrap();
        WatchdogStatus {
            available: true,
            driver: Some("sp5100_tco".into()),
            running_now: enabled,
            enabled,
            nowayout: false,
            change_needs_reboot: false,
        }
    }
}

impl WatchdogControl for FakeWatchdog {
    fn status(&self) -> Result<WatchdogStatus, PlatformError> {
        std::thread::sleep(self.delay);
        Ok(self.snapshot())
    }

    fn set_enabled(&self, enabled: bool) -> Result<WatchdogStatus, PlatformError> {
        std::thread::sleep(self.delay);
        if self.fail {
            return Err(PlatformError::Io("no watchdog device".into()));
        }
        *self.enabled.lock().unwrap() = enabled;
        Ok(self.snapshot())
    }

    fn apply_at_start(&self) -> Result<(), PlatformError> {
        Ok(())
    }
}

async fn serve_with_watchdog(watchdog: Option<Arc<dyn WatchdogControl>>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir, 65536);
    let (hwd, sim) = start_hwd(&cfg);
    let listener = bind(&cfg.socket_path, 0o660).expect("socket binds");
    tokio::spawn(serve(listener, hwd.clone(), watchdog, 65536));
    Fixture {
        path: cfg.socket_path.clone(),
        _dir: dir,
        hwd,
        sim,
    }
}

#[tokio::test]
async fn watchdog_status_over_socket() {
    let fake = FakeWatchdog::new(Duration::ZERO, false);
    let f = serve_with_watchdog(Some(fake)).await;
    let mut c = Client::connect(&f.path).await;
    let body = c.ok(json!({"type": "get_watchdog"})).await;
    assert_eq!(body["type"], "watchdog", "{body}");
    assert_eq!(body["enabled"], false, "{body}");
    assert_eq!(body["available"], true, "{body}");
}

#[tokio::test]
async fn set_watchdog_over_socket_reports_new_status() {
    let fake = FakeWatchdog::new(Duration::ZERO, false);
    let f = serve_with_watchdog(Some(fake)).await;
    let mut c = Client::connect(&f.path).await;
    let on = c.ok(json!({"type": "set_watchdog", "enabled": true})).await;
    assert_eq!(on["type"], "watchdog", "{on}");
    assert_eq!(on["enabled"], true, "{on}");
    let seen = c.ok(json!({"type": "get_watchdog"})).await;
    assert_eq!(seen["enabled"], true, "{seen}");
    let off = c
        .ok(json!({"type": "set_watchdog", "enabled": false}))
        .await;
    assert_eq!(off["enabled"], false, "{off}");
}

#[tokio::test]
async fn watchdog_platform_failure_is_platform_error() {
    let fake = FakeWatchdog::new(Duration::ZERO, true);
    let f = serve_with_watchdog(Some(fake)).await;
    let mut c = Client::connect(&f.path).await;
    let resp = c
        .call(json!({"type": "set_watchdog", "enabled": true}))
        .await;
    assert_eq!(resp["err"]["code"], "platform", "{resp}");
    assert!(
        resp["err"]["message"]
            .as_str()
            .unwrap()
            .contains("no watchdog device"),
        "{resp}"
    );
}

#[tokio::test]
async fn watchdog_unavailable_is_platform_error() {
    let f = serve_with_watchdog(None).await;
    let mut c = Client::connect(&f.path).await;
    for req in [
        json!({"type": "get_watchdog"}),
        json!({"type": "set_watchdog", "enabled": true}),
    ] {
        let resp = c.call(req).await;
        assert_eq!(resp["err"]["code"], "platform", "{resp}");
        assert_eq!(
            resp["err"]["message"], "watchdog control is not available",
            "{resp}"
        );
    }
}

#[tokio::test]
async fn watchdog_request_does_not_hold_core_lock() {
    let fake = FakeWatchdog::new(Duration::from_millis(500), false);
    let f = serve_with_watchdog(Some(fake)).await;
    let mut slow = Client::connect(&f.path).await;
    let mut quick = Client::connect(&f.path).await;
    // Warm-up, so connection setup is not part of the measured time.
    quick.ok(json!({"type": "hello"})).await;

    slow.send_raw(b"{\"v\":3,\"id\":1,\"req\":{\"type\":\"set_watchdog\",\"enabled\":true}}\n")
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    let status = quick.ok(json!({"type": "get_status"})).await;
    assert_eq!(status["type"], "status");
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "get_status waited {:?}",
        started.elapsed()
    );

    let reply = slow.read_line().await.expect("watchdog answer");
    assert_eq!(reply["ok"]["enabled"], true, "{reply}");
}
