//! Integration tests for core count resolution, ceiling/boost events, and
//! waiting without paid consultations when a knob of the current phase is not
//! offered on real hardware.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{ConsultReason, Purpose};
use aituner_brain::{
    BrainConfig, Clock, Command, ExecConfig, ExecOutcome, Executor, ExecutorParts, HistoryStore,
    ManualClock, PaceSetting, ProviderLookup, ProviderSource, Session, SocketHwdClient, expand,
};
use aituner_platform::{KernelError, KernelErrorKind, PhysicalCore};
use aituner_schema::{
    BrainStatus, CoreSelector, EventKind, Goal, KnobId, PatternKind, PhaseTest, PlannedPattern,
    Sampling, Stage, TestMode, WaitReason,
};
use tokio::sync::watch;

use crate::executor::START_MS;
use crate::support::{
    CountingHwd, REAL_BOOST, REAL_PPT, RealBench, RealHwd, RealHwdOptions, restart_real_hwd,
    start_real_hwd,
};

fn id(s: &str) -> KnobId {
    s.parse().unwrap()
}

fn empty_status() -> BrainStatus {
    BrainStatus {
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
        language: Default::default(),
        model_explain: None,
        kept_loads: None,
        kept_gain: None,
        gain_measurement: None,
        trial_minutes: None,
    }
}

fn cfg() -> ExecConfig {
    let mut cfg = ExecConfig::from(&BrainConfig::default());
    cfg.model = "model".into();
    cfg.baseline = Duration::from_secs(60);
    cfg.hwd_retry = Duration::from_secs(60);
    cfg.sleeping_retry = Duration::from_secs(60);
    cfg.no_key_retry = Duration::from_secs(60);
    cfg.budget_recheck = Duration::from_secs(60);
    cfg.no_connection_retry = Duration::from_secs(60);
    cfg.invalid_answer_retry = Duration::from_secs(60);
    cfg.monitor_interval = Duration::from_secs(300);
    cfg.co_recheck = Duration::from_secs(60);
    cfg
}

fn eight_cores() -> Vec<PhysicalCore> {
    (0..8)
        .map(|index| PhysicalCore {
            index,
            logical_cpus: vec![index, index + 8],
            package: 0,
            core_id: index,
            l3_id: None,
        })
        .collect()
}

fn provider_source(provider: Arc<FakeProvider>) -> ProviderSource {
    Arc::new(move || {
        let p = provider.clone();
        Box::pin(async move { ProviderLookup::Ready(p) })
    })
}

fn plan_with(goal: Goal, mode: TestMode, knobs: &[&str], pattern: &str) -> aituner_schema::Plan {
    let goal_s = serde_json::to_string(&goal).unwrap();
    let mode_s = serde_json::to_string(&mode).unwrap();
    let knobs_s: Vec<String> = knobs.iter().map(|k| format!("\"{k}\"")).collect();
    let raw = format!(
        r#"{{"schema":"aituner.plan/1","goal":{goal_s},"rationale":"r","phases":[{{
            "id":"p1","knobs":[{}],"strategy":"s",
            "test":{{"mode":{mode_s},"patterns":[{pattern}]}},
            "sampling":{{"interval_s":1,"metrics":[]}},
            "watch_logs":["mce","nvidia_xid","compute_mismatch"],
            "success":"ok","consult":{{"after_minutes":5,"on":["phase_end","error_event"]}}
        }}]}}"#,
        knobs_s.join(",")
    );
    serde_json::from_str(&raw).unwrap()
}

fn decision_json(explain: &str) -> String {
    format!(
        r#"{{"schema":"aituner.decision/1","explain":"{explain}","actions":[],"mark_done":[],"next_consult_minutes":5}}"#
    )
}

async fn setup_real_hwd(dir: &Path, goal: Goal, opts: RealHwdOptions) -> RealHwd {
    let hwd = start_real_hwd(dir, opts).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(goal).unwrap();
    }
    hwd
}

async fn spawn_real(
    hwd: &RealHwd,
    db: &Path,
    provider: Arc<FakeProvider>,
    clock: Arc<ManualClock>,
    bench: RealBench,
) -> (
    Arc<CountingHwd>,
    tokio::sync::mpsc::Sender<Command>,
    watch::Receiver<BrainStatus>,
    tokio::task::JoinHandle<ExecOutcome>,
) {
    let store = HistoryStore::open(db).unwrap();
    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let (status_tx, status_rx) = watch::channel(empty_status());
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(16);
    let mut exec = Executor::new(ExecutorParts {
        hwd: client.clone(),
        providers: provider_source(provider),
        bench: Box::new(bench),
        store,
        clock,
        gate: None,
        cfg: cfg(),
        status: status_tx,
        cores: eight_cores(),
        pace: Arc::new(PaceSetting::in_memory()),
        cpu_use: None,
    });
    let task = tokio::spawn(async move { exec.run(cmd_rx).await });
    (client, cmd_tx, status_rx, task)
}

async fn spawn_real_with_co_hidden(
    hwd: &RealHwd,
    db: &Path,
    client: Arc<CountingHwd>,
    provider: Arc<FakeProvider>,
    clock: Arc<ManualClock>,
    bench: RealBench,
) -> (
    tokio::sync::mpsc::Sender<Command>,
    watch::Receiver<BrainStatus>,
    tokio::task::JoinHandle<ExecOutcome>,
) {
    let _ = hwd;
    let store = HistoryStore::open(db).unwrap();
    let (status_tx, status_rx) = watch::channel(empty_status());
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(16);
    let mut exec = Executor::new(ExecutorParts {
        hwd: client,
        providers: provider_source(provider),
        bench: Box::new(bench),
        store,
        clock,
        gate: None,
        cfg: cfg(),
        status: status_tx,
        cores: eight_cores(),
        pace: Arc::new(PaceSetting::in_memory()),
        cpu_use: None,
    });
    let task = tokio::spawn(async move { exec.run(cmd_rx).await });
    (cmd_tx, status_rx, task)
}

fn load_session(db: &Path) -> Option<Session> {
    HistoryStore::open(db).unwrap().load_session().unwrap()
}

async fn wait_for(limit: Duration, mut pred: impl FnMut() -> bool) {
    tokio::time::timeout(limit, async {
        while !pred() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition timed out");
}

async fn finish_exec(
    cmd_tx: tokio::sync::mpsc::Sender<Command>,
    task: tokio::task::JoinHandle<ExecOutcome>,
) {
    drop(cmd_tx);
    let _ = task.await;
}

/// `each` over 8 physical cores gives 8 runs even when there are no CO knobs.
#[test]
fn each_over_eight_cores_without_co_knobs_gives_eight_runs() {
    let test = PhaseTest {
        mode: TestMode::IdleOnly,
        patterns: vec![PlannedPattern {
            kind: PatternKind::CpuSingleCoreLight,
            core: CoreSelector::Each,
            minutes: 1,
            period_ms: None,
        }],
    };
    let runs = expand(&test, "p1", &Sampling::default(), 0, &eight_cores(), true);
    let cpus: Vec<Option<u32>> = runs.iter().map(|r| r.cpu).collect();
    assert_eq!(cpus.len(), 8, "expected 8 runs, got {cpus:?}");
    assert_eq!(
        cpus,
        (0..8).map(Some).collect::<Vec<_>>(),
        "expected one run per physical core"
    );
}

/// `SavedValuesNotOffered` with a limit knob sets `co_recheck`; a non-limit knob
/// does not.
#[tokio::test]
async fn saved_values_not_offered_limit_knob_sets_co_recheck() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let hwd = setup_real_hwd(dir.path(), Goal::CoolPerformance, RealHwdOptions::default()).await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    let mut session = Session::new(Goal::CoolPerformance, TestMode::NormalUse);
    session.user_stopped = false;
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        TestMode::NormalUse,
        &[REAL_PPT],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    session.last_consult_ms = START_MS;
    session.last_check_ms = START_MS;
    session.last_look_ms = START_MS;
    session.last_event_seq = Some(0);
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|_| Ok(decision_json("ok"))));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (client, cmd_tx, status_rx, task) =
        spawn_real(&hwd, &db, provider, clock.clone(), bench).await;

    // First inject a non-limit knob event: co_recheck must stay false.
    client.inject_event(EventKind::SavedValuesNotOffered {
        knobs: vec![id("cpu.co.core0")],
    });
    wait_for(Duration::from_secs(5), || {
        load_session(&db).is_some_and(|s| s.last_event_seq.is_some_and(|seq| seq >= 1))
    })
    .await;
    assert!(
        !load_session(&db).unwrap().co_recheck,
        "non-limit knob in SavedValuesNotOffered must not set co_recheck"
    );

    // Now inject a limit knob event: co_recheck must become true.
    client.inject_event(EventKind::SavedValuesNotOffered {
        knobs: vec![id(REAL_PPT)],
    });
    wait_for(Duration::from_secs(2), || {
        load_session(&db).is_some_and(|s| s.co_recheck)
    })
    .await;

    drop(status_rx);
    finish_exec(cmd_tx, task).await;
    assert!(
        load_session(&db).unwrap().co_recheck,
        "limit knob in SavedValuesNotOffered must set co_recheck"
    );
}

/// `LkgOutOfRange` for a boost knob calls `forget_boost_gain`; `BiosLimitLowered`
/// does not.
#[tokio::test]
async fn lkg_out_of_range_for_boost_forgets_gain_but_bios_limit_lowered_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let hwd = setup_real_hwd(
        dir.path(),
        Goal::HighestPerformance,
        RealHwdOptions::default(),
    )
    .await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    let mut session = Session::new(Goal::HighestPerformance, TestMode::NormalUse);
    session.user_stopped = false;
    session.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::NormalUse,
        &[REAL_BOOST],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    session.boost_best_mhz = Some(5600);
    session.boost_plateau = true;
    session.last_consult_ms = START_MS;
    session.last_check_ms = START_MS;
    session.last_look_ms = START_MS;
    session.last_event_seq = Some(0);
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|_| Ok(decision_json("ok"))));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (client, cmd_tx, status_rx, task) =
        spawn_real(&hwd, &db, provider, clock.clone(), bench).await;

    // BiosLimitLowered for boost must NOT forget boost gain.
    client.inject_event(EventKind::BiosLimitLowered {
        knob: id(REAL_BOOST),
        factory: 5550,
        now: 5500,
    });
    wait_for(Duration::from_secs(5), || {
        load_session(&db).is_some_and(|s| s.last_event_seq.is_some_and(|seq| seq >= 1))
    })
    .await;
    let after_bios = load_session(&db).unwrap();
    assert_eq!(after_bios.boost_best_mhz, Some(5600));
    assert!(after_bios.boost_plateau);

    // LkgOutOfRange for boost MUST forget boost gain (and set co_recheck).
    client.inject_event(EventKind::LkgOutOfRange {
        knob: id(REAL_BOOST),
        lkg: 5650,
    });
    wait_for(Duration::from_secs(2), || {
        load_session(&db)
            .is_some_and(|s| s.boost_best_mhz.is_none() && !s.boost_plateau && s.co_recheck)
    })
    .await;

    drop(status_rx);
    finish_exec(cmd_tx, task).await;
    let after_lkg = load_session(&db).unwrap();
    assert_eq!(after_lkg.boost_best_mhz, None);
    assert!(!after_lkg.boost_plateau);
    assert!(after_lkg.co_recheck);
}

/// While a CO knob of the current phase is missing, 24 simulated hours produce
/// zero scheduled paid consultations, errors are still reported at once (and a
/// rejected action on the missing knob does not trigger repeated paid calls),
/// `allowed_knobs` omits the missing knob, `cpu_cores` still reports the layout
/// count, and work resumes when the knob returns.
#[tokio::test]
async fn missing_co_knob_waits_24h_without_paid_consults_reports_errors_and_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let opts = RealHwdOptions {
        hide_co: true,
        ..RealHwdOptions::default()
    };
    let hwd = setup_real_hwd(dir.path(), Goal::CoolPerformance, opts).await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    let mut session = Session::new(Goal::CoolPerformance, TestMode::NormalUse);
    session.user_stopped = false;
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        TestMode::NormalUse,
        &["cpu.co.core0"],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    session.pending_reasons = vec![ConsultReason::Scheduled];
    session.last_consult_ms = START_MS;
    session.last_check_ms = START_MS;
    session.last_look_ms = START_MS;
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|_| {
        Ok(
            r#"{"schema":"aituner.decision/1","explain":"try missing","actions":[{"knob":"cpu.co.core0","value":-5}],"mark_done":[],"next_consult_minutes":5}"#
                .into(),
        )
    }));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (_client, cmd_tx, mut status_rx, task) =
        spawn_real(&hwd, &db, provider.clone(), clock.clone(), bench.clone()).await;

    // Wait until executor reaches Waiting stage while CO knob is missing.
    tokio::time::timeout(Duration::from_secs(2), async {
        while status_rx.borrow().stage != Stage::Waiting {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("executor should wait while phase knob is missing");
    {
        let st = status_rx.borrow();
        assert_eq!(st.waiting, Some(WaitReason::KnobNotOffered));
        assert_eq!(st.missing_knobs, vec![id("cpu.co.core0")]);
    }

    // Advance 24 simulated hours: 0 paid consultations must be made.
    for _ in 0..24 {
        clock.advance(Duration::from_secs(3600));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let calls_after_24h = provider.requests().len();
    assert_eq!(
        calls_after_24h, 0,
        "missing CO knob must cost 0 paid consultations in 24 simulated hours"
    );

    // An error in the kernel log MUST still be reported at once.
    bench.push_error(KernelError {
        kind: KernelErrorKind::Mce,
        cpu: Some(0),
        // Ahead of the clock: the executor may just have looked at this
        // millisecond and moved its mark past it.
        at_unix_ms: clock.now_unix_ms() + 60_000,
        line: "mce test error".into(),
    });
    clock.advance(Duration::from_secs(360));
    wait_for(Duration::from_secs(5), || provider.requests().len() == 1).await;
    {
        let reqs = provider.requests();
        assert_eq!(reqs[0].purpose, Purpose::Decision);
        let text = &reqs[0].messages[1].content;
        let (_, json) = text.split_once("```json\n").expect("json block");
        let ctx_val: serde_json::Value =
            serde_json::from_str(json.trim_end_matches("\n```")).expect("consult context json");
        let ctx: aituner_ai::ConsultContext =
            serde_json::from_value(ctx_val.clone()).expect("consult context");
        assert!(
            !ctx.allowed_knobs.contains(&id("cpu.co.core0")),
            "allowed_knobs must omit missing knob: {:?}",
            ctx.allowed_knobs
        );
        assert_eq!(
            ctx_val.get("cpu_cores").and_then(|v| v.as_u64()),
            Some(8),
            "cpu_cores must come from processor layout"
        );
    }

    // The rejected action on missing cpu.co.core0 must NOT trigger follow-up
    // paid consultations while the knob remains missing.
    for _ in 0..3 {
        clock.advance(Duration::from_secs(3600));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        provider.requests().len(),
        1,
        "ConsultReason::Rejected while knob is missing must not cause extra paid calls"
    );

    // Bring the CO knob back by restarting hwd with CO knobs offered again.
    let _hwd = restart_real_hwd(hwd, dir.path(), RealHwdOptions::default()).await;
    clock.advance(Duration::from_secs(360));
    wait_for(Duration::from_secs(5), || provider.requests().len() >= 2).await;
    assert!(
        status_rx.borrow().missing_knobs.is_empty(),
        "missing_knobs should clear when the knob returns"
    );

    finish_exec(cmd_tx, task).await;
}

/// `BrainStatus::missing_knobs` clears immediately on `Stop` and when entering
/// `Monitoring`.
#[tokio::test]
async fn missing_knobs_clears_on_stop_and_monitoring() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let opts = RealHwdOptions {
        hide_co: true,
        ..RealHwdOptions::default()
    };
    let hwd = setup_real_hwd(dir.path(), Goal::CoolPerformance, opts).await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    let mut session = Session::new(Goal::CoolPerformance, TestMode::NormalUse);
    session.user_stopped = false;
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        TestMode::NormalUse,
        &["cpu.co.core0"],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    session.last_consult_ms = START_MS;
    session.last_check_ms = START_MS;
    session.last_look_ms = START_MS;
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|_| Ok(decision_json("ok"))));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (_client, cmd_tx, mut status_rx, task) =
        spawn_real(&hwd, &db, provider, clock.clone(), bench).await;

    tokio::time::timeout(Duration::from_secs(2), async {
        while status_rx.borrow().missing_knobs.is_empty() {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("missing_knobs should be reported");

    cmd_tx.send(Command::Stop).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while status_rx.borrow().stage != Stage::Stopped
            || !status_rx.borrow().missing_knobs.is_empty()
        {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("Stop must clear missing_knobs");

    finish_exec(cmd_tx, task).await;

    // Now test monitoring transition: phase already completed -> monitoring clears missing_knobs.
    let mut session = load_session(&db).unwrap();
    session.user_stopped = false;
    session.phase_index = session.plan.as_ref().unwrap().phases.len();
    HistoryStore::open(&db)
        .unwrap()
        .save_session(&session)
        .unwrap();
    let provider = Arc::new(FakeProvider::responder(|_| Ok(decision_json("ok"))));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (_client, cmd_tx, status_rx, task) = spawn_real(&hwd, &db, provider, clock, bench).await;
    wait_for(Duration::from_secs(2), || {
        status_rx.borrow().stage == Stage::Monitoring
    })
    .await;
    assert!(
        status_rx.borrow().missing_knobs.is_empty(),
        "monitoring must not report missing_knobs"
    );
    finish_exec(cmd_tx, task).await;
}

/// Live executor that published non-empty `missing_knobs` clears them when
/// transitioning directly into `Stage::Monitoring` (without restarting the
/// executor).
#[tokio::test]
async fn missing_knobs_clears_live_on_monitoring_transition() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let opts = RealHwdOptions {
        hide_co: true,
        ..RealHwdOptions::default()
    };
    let hwd = setup_real_hwd(dir.path(), Goal::CoolPerformance, opts).await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    let mut session = Session::new(Goal::CoolPerformance, TestMode::NormalUse);
    session.user_stopped = false;
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        TestMode::NormalUse,
        &["cpu.co.core0"],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    session.done_knobs.push(id(REAL_PPT));
    session.pending_reasons = vec![ConsultReason::Scheduled];
    session.last_consult_ms = START_MS;
    session.last_check_ms = START_MS;
    session.last_look_ms = START_MS;
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|_| {
        Ok(
            r#"{"schema":"aituner.decision/1","explain":"switch to done knob","actions":[],"mark_done":[],"next_consult_minutes":5,"plan_revision":{"schema":"aituner.plan/1","goal":"cool_performance","rationale":"r","phases":[{"id":"p1","knobs":["cpu.ppt_w"],"strategy":"s","test":{"mode":"normal_use","patterns":[{"kind":"idle","minutes":1}]},"sampling":{"interval_s":1,"metrics":[]},"watch_logs":["mce","nvidia_xid","compute_mismatch"],"success":"ok","consult":{"after_minutes":5,"on":["phase_end","error_event"]}}]}}"#
                .into(),
        )
    }));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (_client, cmd_tx, mut status_rx, task) =
        spawn_real(&hwd, &db, provider.clone(), clock.clone(), bench.clone()).await;

    tokio::time::timeout(Duration::from_secs(2), async {
        while status_rx.borrow().missing_knobs.is_empty() {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("missing_knobs should be reported while cpu.co.core0 is hidden");
    assert_eq!(status_rx.borrow().missing_knobs, vec![id("cpu.co.core0")]);

    // Trigger an urgent consultation that revises the plan to a phase whose
    // only knob is already done, transitioning live into Stage::Monitoring.
    bench.push_error(KernelError {
        kind: KernelErrorKind::Mce,
        cpu: Some(0),
        // Ahead of the clock, as above.
        at_unix_ms: clock.now_unix_ms() + 60_000,
        line: "mce error".into(),
    });
    clock.advance(Duration::from_secs(360));
    tokio::time::timeout(Duration::from_secs(5), async {
        while status_rx.borrow().stage != Stage::Monitoring {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("live executor should transition into Stage::Monitoring");
    assert!(
        status_rx.borrow().missing_knobs.is_empty(),
        "live transition to Stage::Monitoring must clear missing_knobs, got {:?}",
        status_rx.borrow().missing_knobs
    );

    finish_exec(cmd_tx, task).await;
}

/// Live executor that published non-empty `missing_knobs` refreshes them when
/// entering `Stage::Testing` after the missing knob returns.
#[tokio::test]
async fn missing_knobs_refreshes_live_on_entering_testing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let hwd = setup_real_hwd(dir.path(), Goal::CoolPerformance, RealHwdOptions::default()).await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    let mut session = Session::new(Goal::CoolPerformance, TestMode::NormalUse);
    session.user_stopped = false;
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        TestMode::NormalUse,
        &[REAL_PPT, "cpu.co.core0"],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    session.pending_reasons = vec![ConsultReason::Scheduled];
    session.last_consult_ms = START_MS;
    session.last_check_ms = START_MS;
    session.last_look_ms = START_MS;
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    client.hide_co_knobs(true);
    let client_for_cb = client.clone();
    let provider = Arc::new(FakeProvider::responder(move |_| {
        // Bring the missing CO knob back right as the urgent consultation
        // starts a trial on the offered PPT knob.
        client_for_cb.hide_co_knobs(false);
        Ok(
            r#"{"schema":"aituner.decision/1","explain":"try ppt","actions":[{"knob":"cpu.ppt_w","value":990}],"mark_done":[],"next_consult_minutes":5}"#
                .into(),
        )
    }));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (cmd_tx, mut status_rx, task) = spawn_real_with_co_hidden(
        &hwd,
        &db,
        client,
        provider.clone(),
        clock.clone(),
        bench.clone(),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(2), async {
        while status_rx.borrow().missing_knobs.is_empty() {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("missing_knobs should be reported while cpu.co.core0 is hidden");
    assert_eq!(status_rx.borrow().missing_knobs, vec![id("cpu.co.core0")]);

    // Trigger an urgent consultation that starts a trial on the offered knob.
    bench.push_error(KernelError {
        kind: KernelErrorKind::Mce,
        cpu: Some(0),
        // Ahead of the clock: the executor may just have looked at this
        // millisecond and moved its mark past it.
        at_unix_ms: clock.now_unix_ms() + 60_000,
        line: "mce error".into(),
    });
    clock.advance(Duration::from_secs(360));
    // The PPT trial is a limit trial, which without an idle gate is run only
    // when the user asks.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !status_rx.borrow().trial_waits {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("the limit trial should wait");
    cmd_tx.send(Command::TestNow).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while status_rx.borrow().stage != Stage::Testing {
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("live executor should enter Stage::Testing");
    assert!(
        status_rx.borrow().missing_knobs.is_empty(),
        "entering Stage::Testing after the missing knob returned must clear missing_knobs, got {:?}",
        status_rx.borrow().missing_knobs
    );

    finish_exec(cmd_tx, task).await;
}

/// Deferred `Start` while `hwd` is temporarily unreachable still drops a plan
/// with missing knobs once `hwd` becomes reachable during reconciliation.
#[tokio::test]
async fn deferred_start_when_hwd_returns_without_plan_knob_drops_plan() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let opts = RealHwdOptions {
        hide_co: true,
        ..RealHwdOptions::default()
    };
    let hwd = setup_real_hwd(dir.path(), Goal::CoolPerformance, opts).await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    // Simulate a Start that ran while hwd was unreachable: goal_pending is true
    // and goal_pending_reset is None, while the saved plan names missing cpu.co.core0.
    let mut session = Session::new(Goal::CoolPerformance, TestMode::NormalUse);
    session.user_stopped = false;
    session.goal_pending = true;
    session.goal_pending_reset = None;
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        TestMode::NormalUse,
        &["cpu.co.core0"],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|req| {
        if req.purpose == Purpose::Plan {
            Ok(r#"{"schema":"aituner.plan/1","goal":"cool_performance","rationale":"r","phases":[{"id":"p1","knobs":["cpu.ppt_w"],"strategy":"s","test":{"mode":"normal_use","patterns":[{"kind":"idle","minutes":1}]},"sampling":{"interval_s":1,"metrics":[]},"watch_logs":["mce","nvidia_xid","compute_mismatch"],"success":"ok","consult":{"after_minutes":5,"on":["phase_end","error_event"]}}]}"#.into())
        } else {
            Ok(decision_json("ok"))
        }
    }));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (_client, cmd_tx, _status_rx, task) =
        spawn_real(&hwd, &db, provider.clone(), clock, bench).await;

    wait_for(Duration::from_secs(2), || {
        provider
            .requests()
            .iter()
            .any(|r| r.purpose == Purpose::Plan)
            && load_session(&db).is_some_and(|s| {
                !s.goal_pending
                    && s.plan
                        .as_ref()
                        .is_some_and(|p| p.phases[0].knobs == [id(REAL_PPT)])
            })
    })
    .await;

    finish_exec(cmd_tx, task).await;
}

/// A start by the user while a knob of the saved plan is not offered drops the
/// plan.
#[tokio::test]
async fn start_while_plan_knob_missing_drops_plan() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("brain.db");
    let opts = RealHwdOptions {
        hide_co: true,
        ..RealHwdOptions::default()
    };
    let hwd = setup_real_hwd(dir.path(), Goal::CoolPerformance, opts).await;
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store
        .save_baseline(true, &[], START_MS)
        .expect("baseline saved");
    let mut session = Session::new(Goal::CoolPerformance, TestMode::NormalUse);
    session.user_stopped = true;
    session.plan = Some(plan_with(
        Goal::CoolPerformance,
        TestMode::NormalUse,
        &["cpu.co.core0"],
        r#"{"kind":"idle","minutes":1}"#,
    ));
    store.save_session(&session).unwrap();
    drop(store);

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|req| {
        if req.purpose == Purpose::Plan {
            Ok(r#"{"schema":"aituner.plan/1","goal":"cool_performance","rationale":"r","phases":[{"id":"p1","knobs":["cpu.ppt_w"],"strategy":"s","test":{"mode":"normal_use","patterns":[{"kind":"idle","minutes":1}]},"sampling":{"interval_s":1,"metrics":[]},"watch_logs":["mce","nvidia_xid","compute_mismatch"],"success":"ok","consult":{"after_minutes":5,"on":["phase_end","error_event"]}}]}"#.into())
        } else {
            Ok(decision_json("ok"))
        }
    }));
    let bench = RealBench::new(hwd.cpu.clone(), Some(clock.clone()));
    let (_client, cmd_tx, _status_rx, task) =
        spawn_real(&hwd, &db, provider.clone(), clock, bench).await;

    cmd_tx
        .send(Command::Start {
            goal: Goal::CoolPerformance,
            test_mode: TestMode::NormalUse,
        })
        .await
        .unwrap();

    // The old plan (which named missing cpu.co.core0) must be dropped and a
    // new plan requested from the provider.
    wait_for(Duration::from_secs(2), || {
        provider
            .requests()
            .iter()
            .any(|r| r.purpose == Purpose::Plan)
            && load_session(&db).is_some_and(|s| {
                s.plan
                    .as_ref()
                    .is_some_and(|p| p.phases[0].knobs == [id(REAL_PPT)])
            })
    })
    .await;

    finish_exec(cmd_tx, task).await;
}
