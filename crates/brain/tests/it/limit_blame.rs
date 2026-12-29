//! Real-hardware test rig checks, limit-trial blame, the `gpu.power_limit_w`
//! brake (including in the simulator), and coverage of boost/reconcile/deferred
//! edge cases.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{
    AiError, CompletionRequest, ConsultContext, ConsultReason, Purpose, RejectReason, Rejected,
    TrialOutcome, TrialRecord,
};
use aituner_brain::{
    BenchRun, BrainConfig, Clock, Command, ExecConfig, ExecOutcome, Executor, ExecutorParts,
    HistoryStore, HwdClient, IdleGate, Interrupt, ManualClock, PaceSetting, PendingTrial,
    ProviderLookup, ProviderSource, Session, SocketHwdClient, StepBackTarget, TestBench,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{
    BrainStatus, EventKind, Goal, KnobChange, KnobId, PatternKind, Stage, TestMode,
};
use tokio::sync::watch;

use crate::executor::{START_MS, cores, good_model, until};
use crate::support::{
    CountingHwd, ExecHarness, FakeActivity, FakeAwake, REAL_BOOST, REAL_CO_CORES, REAL_EDC,
    REAL_PPT, REAL_PPT_FACTORY, REAL_TDC, REAL_TEMP, RealBench, RealHwd, RealHwdOptions, RunFault,
    ScriptedBench, SimHwdOptions, clean_observation, known_reference, ppt_speed_pct, real_co_id,
    restart_real_hwd, run_until, spawn_executor, start_real_hwd, start_sim_hwd,
};

pub(crate) fn id(s: &str) -> KnobId {
    s.parse().unwrap()
}

pub(crate) fn co(n: u8) -> String {
    format!("cpu.co.core{n}")
}

pub(crate) fn embedded<T: serde::de::DeserializeOwned>(req: &CompletionRequest) -> T {
    let text = &req.messages[1].content;
    let (_, json) = text.split_once("```json\n").expect("json block");
    serde_json::from_str(json.trim_end_matches("\n```")).expect("context")
}

pub(crate) fn decision_json(
    actions: &[(&str, i32)],
    mark_done: &[(&str, i32)],
    explain: &str,
) -> String {
    let a: Vec<String> = actions
        .iter()
        .map(|(k, v)| format!(r#"{{"knob":"{k}","value":{v}}}"#))
        .collect();
    let d: Vec<String> = mark_done
        .iter()
        .map(|(k, v)| format!(r#"{{"knob":"{k}","final":{v}}}"#))
        .collect();
    format!(
        r#"{{"schema":"aituner.decision/1","explain":"{explain}","actions":[{}],"mark_done":[{}],"next_consult_minutes":5}}"#,
        a.join(","),
        d.join(",")
    )
}

pub(crate) fn plan_with(
    goal: Goal,
    mode: TestMode,
    knobs: &[&str],
    pattern: &str,
) -> aituner_schema::Plan {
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

pub(crate) fn empty_status() -> BrainStatus {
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

pub(crate) fn cfg_for(lang: aituner_ai::Lang) -> ExecConfig {
    let mut cfg = ExecConfig::from(&BrainConfig::default());
    cfg.lang = lang;
    cfg.model = "model".into();
    cfg.baseline = Duration::from_secs(60);
    cfg.hwd_retry = Duration::from_secs(10);
    cfg.sleeping_retry = Duration::from_secs(10);
    cfg.no_key_retry = Duration::from_secs(10);
    cfg.budget_recheck = Duration::from_secs(60);
    cfg.no_connection_retry = Duration::from_secs(60);
    cfg.invalid_answer_retry = Duration::from_secs(60);
    cfg.monitor_interval = Duration::from_secs(300);
    cfg.co_recheck = Duration::from_secs(60);
    cfg
}

pub(crate) fn provider_source(provider: Arc<FakeProvider>) -> ProviderSource {
    Arc::new(move || {
        let p = provider.clone();
        Box::pin(async move { ProviderLookup::Ready(p) })
    })
}

pub(crate) fn keep_real_step(
    hwd: &RealHwd,
    changes: &[(&str, i32)],
) -> impl std::future::Future<Output = ()> {
    let changes: Vec<KnobChange> = changes
        .iter()
        .map(|(k, v)| KnobChange {
            knob: id(k),
            value: *v,
        })
        .collect();
    let shared = hwd.hwd.clone();
    async move {
        let mut core = shared.lock().await;
        core.apply_candidate(&changes, Instant::now()).unwrap();
        core.promote_candidate(Instant::now()).unwrap();
        core.tick(Instant::now() + Duration::from_secs(1));
    }
}

/// Has it on record that the CPU was as fast as at factory with each of these
/// power limits, next to the other kept limits, with boost as it is kept or at
/// factory: for a model that finishes them where they are kept.
pub(crate) async fn known_fast(env: &RealEnv, hwd: &RealHwd, watts: &[i32]) {
    let knobs = hwd.hwd.lock().await.knobs();
    let factory = aituner_ai::measured_factory(&knobs);
    let is_co = |id: &KnobId| id.as_str().starts_with("cpu.co.");
    for boost_kept in [false, true] {
        for &ppt in watts {
            let mut limits: BTreeMap<KnobId, i32> = knobs
                .iter()
                .filter(|k| factory.contains_key(&k.spec.id) && !is_co(&k.spec.id))
                .map(|k| (k.spec.id.clone(), k.lkg))
                .collect();
            limits.insert(id(REAL_PPT), ppt);
            if let (false, Some(&boost)) = (boost_kept, factory.get(&id(REAL_BOOST))) {
                limits.insert(id(REAL_BOOST), boost);
            }
            let co = factory.iter().filter(|(id, _)| is_co(id));
            env.store()
                .record_trial(&TrialRecord {
                    goal: Goal::HighestPerformance,
                    knob: id(REAL_PPT),
                    value: ppt,
                    outcome: TrialOutcome::Passed,
                    at_unix_ms: START_MS - 1,
                    measured: Some(aituner_ai::Measured {
                        slowdown_pct: 0,
                        accepted_pct: 3,
                        limits,
                        co: co.map(|(id, value)| (id.clone(), *value)).collect(),
                        factory: factory.clone(),
                        package_w: None,
                        max_temp_c: None,
                    }),
                    loads: None,
                })
                .unwrap();
        }
    }
}

pub(crate) async fn setup_real_hwd(dir: &std::path::Path, goal: Goal) -> RealHwd {
    let hwd = start_real_hwd(dir, RealHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(goal).unwrap();
    }
    hwd
}

pub(crate) async fn real_lkg(hwd: &RealHwd, name: &str) -> i32 {
    hwd.hwd
        .lock()
        .await
        .knobs()
        .into_iter()
        .find(|k| k.spec.id == id(name))
        .unwrap()
        .lkg
}

pub(crate) struct RealEnv {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) db: std::path::PathBuf,
    pub(crate) clock: Arc<ManualClock>,
    pub(crate) consults: Arc<Mutex<Vec<ConsultContext>>>,
    pub(crate) provider: Arc<FakeProvider>,
    pub(crate) lang: aituner_ai::Lang,
}

impl RealEnv {
    pub(crate) fn new(
        lang: aituner_ai::Lang,
        responder: impl Fn(&CompletionRequest) -> Result<String, AiError> + Send + Sync + 'static,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("history.db");
        let store = HistoryStore::open(&db).unwrap();
        store
            .record_qualification("openrouter", "model", true, true, "ok", START_MS)
            .unwrap();
        store.save_baseline(true, &[], START_MS).unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let consults = Arc::new(Mutex::new(Vec::new()));
        let seen = consults.clone();
        let provider = Arc::new(FakeProvider::responder(move |req| {
            if req.purpose == Purpose::Decision {
                seen.lock().unwrap().push(embedded(req));
            }
            responder(req)
        }));
        Self {
            dir,
            db,
            clock,
            consults,
            provider,
            lang,
        }
    }

    pub(crate) fn store(&self) -> HistoryStore {
        HistoryStore::open(&self.db).unwrap()
    }

    pub(crate) fn session(&self) -> Session {
        self.store().load_session().unwrap().unwrap()
    }

    pub(crate) fn trials(&self) -> Vec<TrialRecord> {
        self.store().trials().unwrap()
    }

    pub(crate) fn consults(&self) -> Vec<ConsultContext> {
        self.consults.lock().unwrap().clone()
    }

    pub(crate) fn spawn(&self, client: Arc<dyn HwdClient>, bench: RealBench) -> ExecHarness {
        let (tx, _) = watch::channel(empty_status());
        let gate = IdleGate::new(
            Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
            Arc::new(FakeAwake::default()),
        );
        let exec = Executor::new(ExecutorParts {
            hwd: client,
            providers: provider_source(self.provider.clone()),
            bench: Box::new(bench),
            store: self.store(),
            clock: self.clock.clone(),
            gate: Some(gate),
            cfg: cfg_for(self.lang),
            status: tx,
            cores: cores(),
            pace: Arc::new(PaceSetting::open(self.dir.path())),
            cpu_use: None,
        });
        spawn_executor(exec, self.clock.clone())
    }
}

pub(crate) fn finish_all_model(req: &CompletionRequest) -> Result<String, AiError> {
    good_model(req)
}

pub(crate) fn make_trial_session(
    goal: Goal,
    mode: TestMode,
    seq: u64,
    phase_knobs: &[&str],
    changes: &[(&str, i32)],
    base: &[(&str, i32)],
) -> Session {
    let mut session = Session::new(goal, mode);
    session.plan = Some(plan_with(
        goal,
        mode,
        phase_knobs,
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    session.last_event_seq = Some(seq);
    session.last_check_ms = START_MS;
    session.speed.reference = Some(known_reference());
    session.trial = Some(PendingTrial {
        changes: changes
            .iter()
            .map(|(k, v)| KnobChange {
                knob: id(k),
                value: *v,
            })
            .collect(),
        done_after: Vec::new(),
        base: base.iter().map(|(k, v)| (id(k), *v)).collect(),
        interruptions: 0,
        applied_ms: None,
        applied_boot: None,
        candidate_id: None,
        apply_unconfirmed: false,
        lacking_cores: None,
        lacking_whole: None,
        idle_test: false,
        limit_trial: false,
        limit_kept: Vec::new(),
        limit_factory: BTreeMap::new(),
        max_slowdown_pct: None,
        retests_co: false,
        broken_attempts: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    session
}

pub(crate) async fn run_until_crash(h: ExecHarness) -> ExecOutcome {
    tokio::time::timeout(Duration::from_secs(20), h.task)
        .await
        .expect("finishes in real time")
        .expect("no panic")
}

/// 1. Rig self-check: 8 CO knobs, boost, PPT, TDC, EDC, temperature,
/// `real_hardware() == true`, speed curve, and fault injection.
#[tokio::test]
async fn rig_exposes_real_knobs_and_ppt_speed_and_faults() {
    let dir = tempfile::tempdir().unwrap();
    let hwd = setup_real_hwd(dir.path(), Goal::HighestPerformance).await;
    let client = SocketHwdClient::new(&hwd.socket);
    let status = client.status().await.unwrap();
    assert!(status.real_hardware);

    let knobs = client.knobs().await.unwrap();
    let ids: Vec<String> = knobs.iter().map(|k| k.spec.id.to_string()).collect();
    for c in 0..REAL_CO_CORES {
        assert!(ids.contains(&co(c)), "missing core {c}");
    }
    for k in [REAL_BOOST, REAL_PPT, REAL_TDC, REAL_EDC, REAL_TEMP] {
        assert!(ids.contains(&k.to_owned()), "missing {k}");
    }
    assert_eq!(ppt_speed_pct(1000), 100.0);
    assert_eq!(ppt_speed_pct(90), 79.0);
    assert_eq!(ppt_speed_pct(65), 64.0);
    assert_eq!(ppt_speed_pct(45), 50.0);

    let clock = Arc::new(ManualClock::new(START_MS));
    let mut bench = RealBench::new(hwd.cpu.clone(), Some(clock));
    let run = BenchRun {
        phase_id: "p1".into(),
        kind: PatternKind::CpuAllCoreHeavy,
        cpu: None,
        period_ms: None,
        duration: Duration::from_secs(60),
        sampling: Duration::from_secs(1),
        metrics: Vec::new(),
        load: true,
    };
    hwd.cpu.set_value(REAL_PPT, 90);
    assert_eq!(
        TestBench::run(&mut bench, &run, aituner_brain::CancelToken::new())
            .await
            .unwrap()
            .window
            .iterations_per_s,
        79.0
    );
    bench.fault_at(1, RunFault::Crash);
    bench.fault_at(
        2,
        RunFault::Mismatch {
            count: 2,
            cpus: vec![3],
        },
    );
    bench.fault_at(3, RunFault::Cut(Interrupt::UserReturned));
    assert_eq!(
        TestBench::run(&mut bench, &run, aituner_brain::CancelToken::new())
            .await
            .unwrap()
            .interrupted,
        Some(Interrupt::Crashed)
    );
    let m = TestBench::run(&mut bench, &run, aituner_brain::CancelToken::new())
        .await
        .unwrap();
    assert_eq!(m.mismatches, 2);
    assert_eq!(m.mismatch_cpus, vec![3]);
    assert_eq!(
        TestBench::run(&mut bench, &run, aituner_brain::CancelToken::new())
            .await
            .unwrap()
            .interrupted,
        Some(Interrupt::UserReturned)
    );
    bench.fault_at(4, RunFault::Error("boom".into()));
    assert!(
        TestBench::run(&mut bench, &run, aituner_brain::CancelToken::new())
            .await
            .is_err()
    );
    bench.set_cpu(hwd.cpu.clone());
    bench.set_boot("boot-test");
    bench.set_clock_mhz(Some(5400.0));
    bench.on_run(Box::new(|_, _| {}));
    bench.push_error(KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: START_MS,
        line: "mce".into(),
        cpu: None,
    });
    assert_eq!(
        TestBench::errors_since(&mut bench, START_MS)
            .await
            .unwrap()
            .len(),
        1
    );
    bench.clear_log();
    assert!(
        TestBench::errors_since(&mut bench, START_MS)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(bench.runs().len(), 5);
    let (tmp_cpu, tmp_handle) = crate::support::RealCpu::new("tmp");
    let _ = tmp_cpu.handle();
    tmp_handle.set_metric("cpu.temp_c", 60.0);
    tmp_handle.set_fail_writes(true);
    tmp_handle.reset_to_factory();
}

/// 2. First unattributed crash on an upward limit trial steps kept CO off
/// factory and boost kept above factory back by `min_margin_steps` steps,
/// and records the limit value with `Crashed`.
#[tokio::test]
async fn first_limit_crash_steps_back_kept_co_and_boost_by_margin_and_records_limit() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (&co(1), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_BOOST, 5600), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let client = Arc::new(SocketHwdClient::new(&hwd.socket));
    let h = env.spawn(client, bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    // Reboot daemon on same state directory so it emits CandidateCrashed.
    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    env.clock.advance(Duration::from_secs(30));
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    let client = Arc::new(SocketHwdClient::new(&hwd.socket));
    let mut h = env.spawn(client, bench);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    // CO step=1, margin=3: -10 -> -7, -5 -> -2. Boost step=25, margin=2: 5600 -> 5550.
    assert_eq!(real_lkg(&hwd, &co(0)).await, -7);
    assert_eq!(real_lkg(&hwd, &co(1)).await, -2);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
    assert_eq!(env.session().limit_crash_streak, 1);
    let trials = env.trials();
    assert!(
        trials.iter().any(|t| t.knob == id(REAL_PPT)
            && t.value == 1000
            && t.outcome == TrialOutcome::Crashed),
        "{trials:?}"
    );
    assert!(
        trials.iter().any(|t| t.knob == real_co_id(0)
            && t.value == -10
            && t.outcome == TrialOutcome::Crashed),
        "{trials:?}"
    );
    assert!(
        trials.iter().any(|t| t.knob == id(REAL_BOOST)
            && t.value == 5600
            && t.outcome == TrialOutcome::Crashed),
        "{trials:?}"
    );
}

/// 3. A downward limit trial crash uses the exact same blame rule.
#[tokio::test]
async fn downward_limit_trial_crash_blames_kept_co_and_boost_by_margin() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(2), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(2), -10)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 90)],
            &[(REAL_PPT, 1000)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(2)).await, -7);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
    assert!(
        env.trials()
            .iter()
            .any(|t| t.knob == id(REAL_PPT) && t.value == 90 && t.outcome == TrialOutcome::Crashed)
    );
}

/// 4. Limit trial MCE without a named core steps back kept CO and boost by
/// `min_margin_steps` and records the limit value with `Mce`.
#[tokio::test]
async fn limit_trial_unattributed_mce_steps_back_kept_values_by_margin() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_BOOST, 5600), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(
        0,
        RunFault::Kernel(KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: START_MS + 1000,
            line: "mce: unattributed".into(),
            cpu: None,
        }),
    );
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(0)).await, -7);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
    let trials = env.trials();
    assert!(
        trials
            .iter()
            .any(|t| t.knob == id(REAL_PPT) && t.value == 1000 && t.outcome == TrialOutcome::Mce),
        "{trials:?}"
    );
}

/// 5. Limit trial wrong computation without a named core steps back kept CO and
/// boost by `min_margin_steps` and records the limit value with
/// `ComputeMismatch`.
#[tokio::test]
async fn limit_trial_unattributed_mismatch_steps_back_kept_values_by_margin() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(3), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(3), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: Vec::new(),
        },
    );
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(3)).await, -7);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
    assert!(env.trials().iter().any(|t| {
        t.knob == id(REAL_PPT) && t.value == 1000 && t.outcome == TrialOutcome::ComputeMismatch
    }));
}

/// 6. A core named by an MCE during a limit trial is owed a step back alone.
#[tokio::test]
async fn limit_trial_named_core_mce_steps_back_that_core_alone() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (&co(3), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (&co(3), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(
        0,
        RunFault::Kernel(KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: START_MS + 1000,
            line: "mce on cpu 3".into(),
            cpu: Some(3),
        }),
    );
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(0)).await, -10);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5575);
    assert!(real_lkg(&hwd, &co(3)).await > -10);
    assert_eq!(env.session().limit_crash_streak, 0);
    assert!(
        env.trials()
            .iter()
            .any(|t| t.knob == id(REAL_PPT) && t.value == 1000 && t.outcome == TrialOutcome::Mce)
    );
}

/// 7. A core named by `mismatch_cpus` during a limit trial is owed a step back
/// alone (`mismatch_cpus` passes through `condemn` and `fail_trial`).
#[tokio::test]
async fn limit_trial_named_core_mismatch_steps_back_that_core_alone() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (&co(4), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (&co(4), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: vec![12], // logical CPU 12 belongs to physical core 4
        },
    );
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(0)).await, -10);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5575);
    assert!(real_lkg(&hwd, &co(4)).await > -10);
    assert_eq!(env.session().limit_crash_streak, 0);
    assert!(env.trials().iter().any(|t| {
        t.knob == id(REAL_PPT) && t.value == 1000 && t.outcome == TrialOutcome::ComputeMismatch
    }));
}

/// 8. A CO knob that the limit trial itself changes is blamed at its trial
/// value (not its kept value).
#[tokio::test]
async fn limit_trial_changing_co_blames_it_at_trial_value() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (&co(1), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (&co(1), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT, &co(0)],
            &[(REAL_PPT, 1000), (&co(0), -15)],
            &[(REAL_PPT, 90), (&co(0), -10)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    let trials = env.trials();
    assert!(
        trials.iter().any(|t| t.knob == real_co_id(0)
            && t.value == -15
            && t.outcome == TrialOutcome::Crashed),
        "{trials:?}"
    );
    assert!(
        !trials.iter().any(|t| t.knob == real_co_id(0)
            && t.value == -10
            && t.outcome == TrialOutcome::Crashed),
        "kept value of trial's own CO knob must not be blamed: {trials:?}"
    );
    assert_eq!(real_lkg(&hwd, &co(0)).await, -10);
    assert_eq!(real_lkg(&hwd, &co(1)).await, -7);
    assert!(
        trials.iter().any(|t| t.knob == id(REAL_PPT)
            && t.value == 1000
            && t.outcome == TrialOutcome::Crashed),
        "{trials:?}"
    );
}

/// 9. Kept values are stored with the trial before apply; blame uses them even
/// when the daemon omits CO and boost knobs after the crash.
#[tokio::test]
async fn limit_trial_crash_uses_stored_kept_values_when_daemon_hides_knobs() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_PPT, 90)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let stored = env.session().trial.unwrap();
    assert!(stored.limit_trial);
    assert!(
        stored.limit_kept.contains(&KnobChange {
            knob: real_co_id(0),
            value: -10
        }),
        "{:?}",
        stored.limit_kept
    );
    assert!(
        stored.limit_kept.contains(&KnobChange {
            knob: id(REAL_BOOST),
            value: 5575
        }),
        "{:?}",
        stored.limit_kept
    );

    // Reboot with CO and boost hidden from the daemon.
    let hwd = restart_real_hwd(
        hwd,
        env.dir.path(),
        RealHwdOptions {
            hide_co: true,
            hide_boost: true,
            ..RealHwdOptions::default()
        },
    )
    .await;
    known_fast(&env, &hwd, &[90]).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    let owed = env.session().owed_step_backs;
    assert!(
        owed.iter()
            .any(|o| o.knob == real_co_id(0) && o.kept == -10)
    );
    assert!(
        owed.iter()
            .any(|o| o.knob == id(REAL_BOOST) && o.kept == 5575)
    );
}

/// 10. A second unattributed crash without a passed limit trial in between
/// puts all kept CO and boost values to factory; a passed limit trial in
/// between resets the streak.
#[tokio::test]
async fn second_limit_crash_puts_all_to_factory_and_pass_resets_streak() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_BOOST, 5600), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[80, 90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();

    // Crash 1 -> margin step back (-10 -> -7, 5600 -> 5550).
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    assert_eq!(real_lkg(&hwd, &co(0)).await, -7);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
    assert_eq!(env.session().limit_crash_streak, 1);

    // Passing a limit trial resets the streak.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        seq,
        &[REAL_PPT],
        &[(REAL_PPT, 80)],
        &[(REAL_PPT, 90)],
    );
    s.limit_crash_streak = env.session().limit_crash_streak;
    env.store().save_session(&s).unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.never_slower();
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    assert_eq!(env.session().limit_crash_streak, 0);

    // Crash after reset -> only margin again (-7 -> -4), NOT factory.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 90)],
            &[(REAL_PPT, 80)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    // The one the saved reference is of, so that the trial runs at once.
    bench.set_boot("boot-0");
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    assert_eq!(real_lkg(&hwd, &co(0)).await, -4);
    assert_eq!(env.session().limit_crash_streak, 1);

    // Second crash without a passed limit trial -> straight to factory (0).
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        seq,
        &[REAL_PPT],
        &[(REAL_PPT, 1000)],
        &[(REAL_PPT, 80)],
    );
    s.limit_crash_streak = env.session().limit_crash_streak;
    env.store().save_session(&s).unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.set_boot("boot-0");
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);
    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;
    assert_eq!(real_lkg(&hwd, &co(0)).await, 0);
    assert_eq!(env.session().limit_crash_streak, 2);
}

/// 11. Crash with everything else at factory stops limit trials until the
/// user starts again; saved across restart; status and `explain` say that the
/// computer crashed at factory voltage settings (EN and TR).
#[tokio::test]
async fn limit_crash_at_factory_stops_limit_trials_until_start() {
    for (lang, expected) in [
        (aituner_ai::Lang::En, "factory voltage settings"),
        (aituner_ai::Lang::Tr, "fabrika gerilim ayarlarında"),
    ] {
        let answers = Arc::new(Mutex::new(VecDeque::from([decision_json(
            &[(REAL_PPT, 1000)],
            &[],
            "try factory",
        )])));
        let a = answers.clone();
        let env = RealEnv::new(lang, move |req| {
            if req.purpose == Purpose::Decision
                && let Some(ans) = a.lock().unwrap().pop_front()
            {
                return Ok(ans);
            }
            finish_all_model(req)
        });
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
        let seq = hwd.hwd.lock().await.status().last_event_seq;
        env.store()
            .save_session(&make_trial_session(
                Goal::HighestPerformance,
                TestMode::IdleOnly,
                seq,
                &[REAL_PPT],
                &[(REAL_PPT, 1000)],
                &[(REAL_PPT, 90)],
            ))
            .unwrap();
        let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
        bench.fault_at(0, RunFault::Crash);
        let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
        assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

        let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
        let client = Arc::new(SocketHwdClient::new(&hwd.socket));
        let mut h = env.spawn(
            client.clone(),
            RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
        );
        let st = until(&mut h, |s| {
            s.limit_trials_stopped && s.stage == Stage::Monitoring
        })
        .await;
        assert!(st.limit_trials_stopped);
        assert!(
            st.last_explain
                .as_deref()
                .is_some_and(|e| e.to_lowercase().contains(expected)),
            "{lang:?}: {:?}",
            st.last_explain
        );
        assert!(env.session().limit_trials_stopped);
        // Model proposed raising PPT, which was refused with LimitTrialsStopped.
        assert!(env.consults().len() >= 2);
        assert!(env.consults().iter().any(|c| c.rejections.iter().any(|r| {
            matches!(
                r,
                Rejected::Action {
                    reason: RejectReason::LimitTrialsStopped,
                    ..
                }
            )
        })));
        h.close().await;

        // Survives brain restart.
        let mut h2 = env.spawn(
            client.clone(),
            RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
        );
        let st2 = until(&mut h2, |s| s.limit_trials_stopped).await;
        assert!(st2.limit_trials_stopped);
        assert!(
            st2.last_explain
                .as_deref()
                .is_some_and(|e| e.to_lowercase().contains(expected)),
            "{lang:?}: {:?}",
            st2.last_explain
        );

        // Starting again clears the stop.
        h2.send(Command::Start {
            goal: Goal::HighestPerformance,
            test_mode: TestMode::IdleOnly,
        })
        .await;
        until(&mut h2, |s| !s.limit_trials_stopped).await;
        assert!(!env.session().limit_trials_stopped);
        h2.close().await;
    }
}

/// 12. Outcome and blame of a limit trial come from the stored trial, not the
/// values in the daemon's `CandidateCrashed` event (empty when candidate equals
/// kept values).
#[tokio::test]
async fn limit_crash_with_empty_event_values_uses_stored_trial() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut session = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        seq,
        &[REAL_PPT],
        &[(REAL_PPT, 90)],
        &[(REAL_PPT, 90)],
    );
    let t = session.trial.as_mut().unwrap();
    t.candidate_id = Some("cand-empty".into());
    t.applied_ms = Some(START_MS);
    t.limit_trial = true;
    t.limit_kept = vec![KnobChange {
        knob: real_co_id(0),
        value: -10,
    }];
    t.limit_factory = BTreeMap::from([(id(REAL_PPT), REAL_PPT_FACTORY)]);
    env.store().save_session(&session).unwrap();

    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    client.inject_event(EventKind::CandidateCrashed {
        values: BTreeMap::new(),
    });
    let mut h = env.spawn(
        client,
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(0)).await, -7);
    assert!(
        env.trials()
            .iter()
            .any(|t| t.knob == id(REAL_PPT) && t.value == 90 && t.outcome == TrialOutcome::Crashed)
    );
}

/// 13. "To factory" for a CO knob whose factory value is barred by a failure
/// point moves to the nearest allowed safer value; a CO knob already safer
/// than factory stays at its kept value.
#[tokio::test]
async fn to_factory_respects_barred_factory_and_keeps_safer_co() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (&co(1), 5)]).await;
    // Failure at -2 bars -4..=0 (margin 3), so nearest allowed safer value is +1.
    env.store()
        .record_trial(&TrialRecord {
            goal: Goal::HighestPerformance,
            knob: real_co_id(0),
            value: -2,
            outcome: TrialOutcome::Mce,
            at_unix_ms: START_MS,
            measured: None,
            loads: None,
        })
        .unwrap();
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.owed_step_backs = vec![
        aituner_brain::OwedStepBack {
            knob: real_co_id(0),
            kept: -10,
            target: StepBackTarget::Factory,
        },
        aituner_brain::OwedStepBack {
            knob: real_co_id(1),
            kept: 5,
            target: StepBackTarget::Factory,
        },
    ];
    env.store().save_session(&s).unwrap();

    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |_| env.session().owed_step_backs.is_empty()).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(0)).await, 1);
    assert_eq!(real_lkg(&hwd, &co(1)).await, 5);
}

/// 14. `UncleanBootAtLkg` while `co_recheck` is set blames the kept values
/// like one during the re-test and clears `co_recheck`.
#[tokio::test]
async fn unclean_boot_at_lkg_while_co_recheck_set_blames_kept_values() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.phase_index = 1;
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.co_recheck = true;
    s.co_recheck_running = false;
    env.store().save_session(&s).unwrap();

    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    client.inject_event(EventKind::UncleanBootAtLkg {
        lkg_is_factory: false,
    });
    let mut h = env.spawn(
        client,
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| {
        s.stage == Stage::Monitoring && !env.session().co_recheck
    })
    .await;
    h.close().await;

    assert!(!env.session().co_recheck);
    assert!(real_lkg(&hwd, &co(0)).await > -10);
    assert!(
        env.trials().iter().any(|t| t.knob == real_co_id(0)
            && t.value == -10
            && t.outcome == TrialOutcome::Crashed)
    );
}

/// 15. In 24 simulated hours with a computer that crashes on every raise,
/// there are at most 3 crashes.
#[tokio::test]
async fn at_most_three_crashes_in_24_simulated_hours() {
    let env = RealEnv::new(aituner_ai::Lang::En, |req| {
        if req.purpose == Purpose::Decision {
            return Ok(decision_json(&[(REAL_PPT, REAL_PPT_FACTORY)], &[], "raise"));
        }
        good_model(req)
    });
    let mut hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_PPT, 90)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.pending_reasons = vec![ConsultReason::PhaseStart];
    s.speed.reference = Some(known_reference());
    env.store().save_session(&s).unwrap();

    let end_ms = START_MS + 24 * 3_600_000;
    let mut crashes = 0u32;
    while env.clock.now_unix_ms() < end_ms {
        let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
        bench.on_fault(Box::new(|_, _, cpu| {
            (cpu.value_of(REAL_PPT) > 90).then_some(RunFault::Crash)
        }));
        let client = Arc::new(SocketHwdClient::new(&hwd.socket));
        let (tx, _) = watch::channel(empty_status());
        let gate = IdleGate::new(
            Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
            Arc::new(FakeAwake::default()),
        );
        let mut exec = Executor::new(ExecutorParts {
            hwd: client,
            providers: provider_source(env.provider.clone()),
            bench: Box::new(bench),
            store: env.store(),
            clock: env.clock.clone(),
            gate: Some(gate),
            cfg: cfg_for(aituner_ai::Lang::En),
            status: tx,
            cores: cores(),
            pace: Arc::new(PaceSetting::open(env.dir.path())),
            cpu_use: None,
        });
        let (commands, inbox) = tokio::sync::mpsc::channel(8);
        let mut status = exec.subscribe();
        let task = tokio::spawn(async move { exec.run(inbox).await });
        let finished_outcome = loop {
            if task.is_finished() {
                break Some(task.await.unwrap());
            }
            if env.clock.now_unix_ms() >= end_ms {
                drop(commands);
                break Some(task.await.unwrap());
            }
            let _ = tokio::time::timeout(Duration::from_millis(5), status.changed()).await;
        };
        if finished_outcome == Some(ExecOutcome::MachineCrashed) {
            crashes += 1;
            assert!(crashes <= 3, "exceeded 3 crashes: {crashes}");
            hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
            env.clock.advance(Duration::from_secs(30));
        }
    }
    assert_eq!(crashes, 3);
    assert!(env.session().limit_trials_stopped);
}

/// 16a. `gpu.power_limit_w` brake works in the simulator too: a model that
/// always answers factory with trials always ending in wrong computation gets
/// only 2 applies in one simulated minute, refuses further raises with the
/// reason without asking an immediate repeat, blames no CPU core, and lets the
/// knob be finished at its kept value.
#[tokio::test]
async fn gpu_power_limit_brake_in_simulator_stops_after_two_failures() {
    const GPU_PWR: &str = "gpu.power_limit_w";
    let dir = tempfile::tempdir().unwrap();
    let hwd = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
        core.apply_candidate(
            &[KnobChange {
                knob: id(GPU_PWR),
                value: 200,
            }],
            Instant::now(),
        )
        .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
        core.apply_candidate(
            &[KnobChange {
                knob: real_co_id(0),
                value: -5,
            }],
            Instant::now(),
        )
        .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    let db = dir.path().join("history.db");
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store.save_baseline(true, &[], START_MS).unwrap();
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[GPU_PWR],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.pending_reasons = vec![ConsultReason::PhaseStart];
    store.save_session(&s).unwrap();

    let consult_times = Arc::new(Mutex::new(Vec::new()));
    let ct = consult_times.clone();
    let clock = Arc::new(ManualClock::new(START_MS));
    let clock_for_model = clock.clone();
    let consults = Arc::new(Mutex::new(Vec::new()));
    let seen = consults.clone();
    let finish_gpu = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fin = finish_gpu.clone();
    let provider = Arc::new(FakeProvider::responder(move |req| {
        if req.purpose == Purpose::Decision {
            ct.lock().unwrap().push(clock_for_model.now_unix_ms());
            seen.lock().unwrap().push(embedded::<ConsultContext>(req));
            if fin.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(decision_json(&[], &[(GPU_PWR, 200)], "keep lowered"));
            }
            return Ok(decision_json(&[(GPU_PWR, 285)], &[], "back to factory"));
        }
        good_model(req)
    }));

    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut bench = ScriptedBench::new(
        (0..2)
            .map(|_| {
                Ok(aituner_brain::Observation {
                    mismatches: 1,
                    ..clean_observation(&BenchRun {
                        phase_id: "p1".into(),
                        kind: PatternKind::CpuAllCoreHeavy,
                        cpu: None,
                        period_ms: None,
                        duration: Duration::from_secs(60),
                        sampling: Duration::from_secs(1),
                        metrics: Vec::new(),
                        load: true,
                    })
                })
            })
            .collect(),
    );
    let c2 = clock.clone();
    bench.on_run(Box::new(move |_| c2.advance(Duration::from_secs(1))));

    let (tx, _) = watch::channel(empty_status());
    let gate = IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
        Arc::new(FakeAwake::default()),
    );
    let exec = Executor::new(ExecutorParts {
        hwd: client.clone(),
        providers: provider_source(provider),
        bench: Box::new(bench),
        store: HistoryStore::open(&db).unwrap(),
        clock: clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(aituner_ai::Lang::En),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir.path())),
        cpu_use: None,
    });
    let mut h = spawn_executor(exec, clock.clone());
    // Wait until the refusal has happened and at least one subsequent
    // scheduled consultation confirms no immediate repeat was asked.
    run_until(
        &mut h,
        |_| consults.lock().unwrap().len() >= 4,
        Duration::from_secs(3600),
    )
    .await;
    assert_eq!(client.count("apply_candidate"), 2);
    let seen_consults = consults.lock().unwrap().clone();
    let times = consult_times.lock().unwrap().clone();
    // Consult 3 was refused by the brake with no immediate repeat: consult 4
    // only fired for `Scheduled` after the full 5-minute wait (not `Rejected`
    // and not within 1 simulated minute).
    assert_eq!(seen_consults[3].reasons, [ConsultReason::Scheduled]);
    assert!(
        times[3] - times[2] >= 5 * 60_000,
        "expected >= 5m wait after brake refusal, got {}ms ({times:?})",
        times[3] - times[2]
    );
    assert!(seen_consults[3].rejections.iter().any(|r| matches!(
        r,
        Rejected::Action {
            reason: RejectReason::GpuPowerLimitRaiseStopped,
            ..
        }
    )));
    // No CPU core was blamed or owed a step back.
    assert!(
        HistoryStore::open(&db)
            .unwrap()
            .load_session()
            .unwrap()
            .unwrap()
            .owed_step_backs
            .is_empty()
    );
    assert_eq!(hwd.sim.value(&real_co_id(0)), -5);

    // Finishing the knob at its kept value succeeds.
    finish_gpu.store(true, std::sync::atomic::Ordering::SeqCst);
    clock.advance(Duration::from_secs(10 * 60));
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    assert!(
        HistoryStore::open(&db)
            .unwrap()
            .load_session()
            .unwrap()
            .unwrap()
            .done_knobs
            .contains(&id(GPU_PWR))
    );
    h.close().await;
}

/// 16b. `gpu.power_limit_w` brake also counts crash, MCE and GPU XID errors,
/// resets on a passed trial of that knob, and resets on `Command::Start`.
#[tokio::test]
async fn gpu_power_limit_brake_counts_crash_mce_and_xid_and_resets_on_pass() {
    const GPU_PWR: &str = "gpu.power_limit_w";
    let dir = tempfile::tempdir().unwrap();
    let hwd = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
        core.apply_candidate(
            &[KnobChange {
                knob: id(GPU_PWR),
                value: 200,
            }],
            Instant::now(),
        )
        .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    let db = dir.path().join("history.db");
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store.save_baseline(true, &[], START_MS).unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|req| {
        if req.purpose == Purpose::Decision {
            return Ok(decision_json(&[], &[], "wait"));
        }
        good_model(req)
    }));
    let run_one = |hwd: &crate::support::SimHwd, obs: aituner_brain::Observation| {
        let store = HistoryStore::open(&db).unwrap();
        let store_check = HistoryStore::open(&db).unwrap();
        let clock = clock.clone();
        let provider = provider.clone();
        let dir_path = dir.path().to_path_buf();
        let socket = hwd.socket.clone();
        async move {
            let (tx, _) = watch::channel(empty_status());
            let gate = IdleGate::new(
                Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
                Arc::new(FakeAwake::default()),
            );
            let exec = Executor::new(ExecutorParts {
                hwd: Arc::new(SocketHwdClient::new(&socket)),
                providers: provider_source(provider),
                bench: Box::new(ScriptedBench::new(vec![Ok(obs)])),
                store,
                clock: clock.clone(),
                gate: Some(gate),
                cfg: cfg_for(aituner_ai::Lang::En),
                status: tx,
                cores: cores(),
                pace: Arc::new(PaceSetting::open(&dir_path)),
                cpu_use: None,
            });
            let mut h = spawn_executor(exec, clock);
            until(&mut h, |_| {
                store_check
                    .load_session()
                    .unwrap()
                    .is_some_and(|s| s.trial.is_none())
            })
            .await;
            h.close().await;
        }
    };
    let clean = clean_observation(&BenchRun {
        phase_id: "p1".into(),
        kind: PatternKind::CpuAllCoreHeavy,
        cpu: None,
        period_ms: None,
        duration: Duration::from_secs(60),
        sampling: Duration::from_secs(1),
        metrics: Vec::new(),
        load: true,
    });

    // 1) MCE failure -> count = 1.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    store
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[GPU_PWR],
            &[(GPU_PWR, 285)],
            &[(GPU_PWR, 200)],
        ))
        .unwrap();
    run_one(
        &hwd,
        aituner_brain::Observation {
            kernel_errors: vec![KernelError {
                kind: KernelErrorKind::Mce,
                at_unix_ms: START_MS + 1000,
                line: "mce".into(),
                cpu: None,
            }],
            ..clean.clone()
        },
    )
    .await;
    assert_eq!(
        store
            .load_session()
            .unwrap()
            .unwrap()
            .gpu_power_return_failures,
        1,
        "session={:?}, trials={:?}",
        store.load_session().unwrap().unwrap().pending_rejections,
        store.trials().unwrap()
    );

    // 2) A passed raise of the GPU power limit resets count to 0.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        seq,
        &[GPU_PWR],
        &[(GPU_PWR, 210)],
        &[(GPU_PWR, 200)],
    );
    s.gpu_power_return_failures = 1;
    store.save_session(&s).unwrap();
    run_one(&hwd, clean.clone()).await;
    assert_eq!(
        store
            .load_session()
            .unwrap()
            .unwrap()
            .gpu_power_return_failures,
        0
    );

    // 3) NvidiaXid failure -> count = 1.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    store
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[GPU_PWR],
            &[(GPU_PWR, 285)],
            &[(GPU_PWR, 180)],
        ))
        .unwrap();
    run_one(
        &hwd,
        aituner_brain::Observation {
            kernel_errors: vec![KernelError {
                kind: KernelErrorKind::NvidiaXid { xid: Some(79) },
                at_unix_ms: START_MS + 2000,
                line: "xid".into(),
                cpu: None,
            }],
            ..clean.clone()
        },
    )
    .await;
    assert_eq!(
        store
            .load_session()
            .unwrap()
            .unwrap()
            .gpu_power_return_failures,
        1,
        "session={:?}, trials={:?}",
        store.load_session().unwrap().unwrap().pending_rejections,
        store.trials().unwrap()
    );

    // The same for a load that crashed.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    store
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[GPU_PWR],
            &[(GPU_PWR, 285)],
            &[(GPU_PWR, 180)],
        ))
        .unwrap();
    run_one(
        &hwd,
        aituner_brain::Observation {
            load_crash: Some(aituner_brain::LoadCrash { cpu: None }),
            ..clean.clone()
        },
    )
    .await;
    assert_eq!(
        store
            .load_session()
            .unwrap()
            .unwrap()
            .gpu_power_return_failures,
        1
    );

    // 4) Crash failure -> count = 2.
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        seq,
        &[GPU_PWR],
        &[(GPU_PWR, 285)],
        &[(GPU_PWR, 180)],
    );
    s.gpu_power_return_failures = 1;
    store.save_session(&s).unwrap();
    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let (tx, _) = watch::channel(empty_status());
    let gate = IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
        Arc::new(FakeAwake::default()),
    );
    let exec = Executor::new(ExecutorParts {
        hwd: client,
        providers: provider_source(provider.clone()),
        bench: Box::new(ScriptedBench::new(vec![Ok(aituner_brain::Observation {
            interrupted: Some(Interrupt::Crashed),
            ..clean.clone()
        })])),
        store: HistoryStore::open(&db).unwrap(),
        clock: clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(aituner_ai::Lang::En),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir.path())),
        cpu_use: None,
    });
    let h = spawn_executor(exec, clock.clone());
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    client.inject_event(EventKind::CandidateCrashed {
        values: BTreeMap::from([(id(GPU_PWR), 285)]),
    });
    let (tx, _) = watch::channel(empty_status());
    let gate = IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
        Arc::new(FakeAwake::default()),
    );
    let exec = Executor::new(ExecutorParts {
        hwd: client,
        providers: provider_source(provider),
        bench: Box::new(ScriptedBench::new(vec![])),
        store: HistoryStore::open(&db).unwrap(),
        clock: clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(aituner_ai::Lang::En),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir.path())),
        cpu_use: None,
    });
    let mut h = spawn_executor(exec, clock);
    let store_check = HistoryStore::open(&db).unwrap();
    until(&mut h, |_| {
        store_check
            .load_session()
            .unwrap()
            .is_some_and(|s| s.gpu_power_return_failures == 2)
    })
    .await;
    assert_eq!(
        store
            .load_session()
            .unwrap()
            .unwrap()
            .gpu_power_return_failures,
        2
    );
    h.close().await;
}

/// 17. Unjudged `CandidatePromoted` of a boost knob that cannot be looked up
/// counts as raised (`boost_plateau = true`).
#[tokio::test]
async fn unjudged_promote_of_unknown_boost_knob_stops_climb() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.phase_index = 1;
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    env.store().save_session(&s).unwrap();

    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    // Inject a promote for the simulator's boost knob name, which RealCpu does not have.
    client.inject_event(EventKind::CandidatePromoted {
        values: BTreeMap::from([(id("cpu.boost_override_mhz"), 25)]),
    });
    let mut h = env.spawn(
        client,
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert!(env.session().boost_plateau);
}

/// 18. A deferred trial keeps its old `base` ONLY on real hardware (on the
/// simulator it updates `base` to the lowered `lkg`).
#[tokio::test]
async fn deferred_trial_keeps_old_base_only_on_real_hardware() {
    let dir = tempfile::tempdir().unwrap();
    let hwd = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
    }
    let db = dir.path().join("history.db");
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store.save_baseline(true, &[], START_MS).unwrap();
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::NormalUse);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::NormalUse,
        &["cpu.boost_override_mhz"],
        r#"{"kind":"cpu_single_core_light","minutes":1}"#,
    ));
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.deferred_trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id("cpu.boost_override_mhz"),
            value: 50,
        }],
        done_after: Vec::new(),
        base: BTreeMap::from([(id("cpu.boost_override_mhz"), 25)]),
        interruptions: 0,
        applied_ms: None,
        applied_boot: None,
        candidate_id: None,
        apply_unconfirmed: false,
        lacking_cores: None,
        lacking_whole: None,
        idle_test: false,
        limit_trial: false,
        limit_kept: Vec::new(),
        limit_factory: BTreeMap::new(),
        max_slowdown_pct: None,
        retests_co: false,
        broken_attempts: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    store.save_session(&s).unwrap();

    let clock = Arc::new(ManualClock::new(START_MS));
    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let provider = Arc::new(FakeProvider::responder(finish_all_model));
    let (tx, _) = watch::channel(empty_status());
    // The base is brought up to date as the trial is applied: what it was
    // while the trial ran is noted.
    let mut bench = ScriptedBench::new(vec![]);
    let ran_from = Arc::new(Mutex::new(None));
    let (noted, at) = (ran_from.clone(), db.clone());
    bench.on_run(Box::new(move |_| {
        let store = HistoryStore::open(&at).unwrap();
        if let Some(trial) = store.load_session().unwrap().unwrap().trial {
            noted.lock().unwrap().get_or_insert(trial.base);
        }
    }));
    let exec = Executor::new(ExecutorParts {
        hwd: client,
        providers: provider_source(provider),
        bench: Box::new(bench),
        store: HistoryStore::open(&db).unwrap(),
        clock: clock.clone(),
        gate: None,
        cfg: cfg_for(aituner_ai::Lang::En),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir.path())),
        cpu_use: None,
    });
    let mut h = spawn_executor(exec, clock);
    until(&mut h, |_| ran_from.lock().unwrap().is_some()).await;
    // Simulator kept lkg = 0 (lower than old base = 25), and updated base to 0.
    let base = ran_from.lock().unwrap().clone().unwrap();
    assert_eq!(base.get(&id("cpu.boost_override_mhz")), Some(&0));
    h.close().await;
}

/// 19. On real hardware, a deferred trial keeps its old `base` only when the
/// user lowered the knob, not when the user raised it.
#[tokio::test]
async fn deferred_trial_replaces_base_when_user_raised_limit() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    // User starts at 80, then raises to 90 while deferred trial targets 100.
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::NormalUse);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::NormalUse,
        &[REAL_PPT],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.deferred_trial = Some(PendingTrial {
        changes: vec![KnobChange {
            knob: id(REAL_PPT),
            value: 100,
        }],
        done_after: Vec::new(),
        base: BTreeMap::from([(id(REAL_PPT), 80)]),
        interruptions: 0,
        applied_ms: None,
        applied_boot: None,
        candidate_id: None,
        apply_unconfirmed: false,
        lacking_cores: None,
        lacking_whole: None,
        idle_test: false,
        limit_trial: false,
        limit_kept: Vec::new(),
        limit_factory: BTreeMap::new(),
        max_slowdown_pct: None,
        retests_co: false,
        broken_attempts: 0,
        not_run: Default::default(),
        progress: Default::default(),
        returns: Default::default(),
        attempt: None,
    });
    env.store().save_session(&s).unwrap();

    // The base is brought up to date as the trial is applied: what it was
    // while the trial ran is noted.
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    let ran_from = Arc::new(Mutex::new(None));
    let (noted, db) = (ran_from.clone(), env.db.clone());
    bench.on_run(Box::new(move |_, _| {
        let store = HistoryStore::open(&db).unwrap();
        if let Some(trial) = store.load_session().unwrap().unwrap().trial {
            noted.lock().unwrap().get_or_insert(trial.base);
        }
    }));
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    until(&mut h, |_| ran_from.lock().unwrap().is_some()).await;
    let base = ran_from.lock().unwrap().clone().unwrap();
    assert_eq!(base.get(&id(REAL_PPT)), Some(&90));
    h.close().await;
}

/// Review fix (Critical 1a): mismatch naming a core at factory still blames
/// other off-factory kept values (e.g. boost kept above factory).
#[tokio::test]
async fn limit_trial_mismatch_naming_core_at_factory_steps_back_boost() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5600), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: vec![3], // core3 is at factory 0
        },
    );
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
    assert_eq!(env.session().limit_crash_streak, 1);
}

/// Review fix (Critical 1b): mismatch naming a core at factory when everything
/// else is at factory trips `limit_trials_stopped`.
#[tokio::test]
async fn limit_trial_mismatch_naming_core_at_factory_stops_when_all_at_factory() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT],
            &[(REAL_PPT, 1000)],
            &[(REAL_PPT, 90)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(
        0,
        RunFault::Mismatch {
            count: 1,
            cpus: vec![3], // core3 and everything else are at factory
        },
    );
    let mut h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    let st = until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert!(st.limit_trials_stopped);
    assert!(env.session().limit_trials_stopped);
}

/// Review fix (Important 1): once the `gpu.power_limit_w` brake has tripped
/// (`>= 2`), a passed lowering does not clear it; only `Command::Start` does.
#[tokio::test]
async fn passed_gpu_power_lowering_does_not_clear_tripped_brake() {
    const GPU_PWR: &str = "gpu.power_limit_w";
    let dir = tempfile::tempdir().unwrap();
    let hwd = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
        core.apply_candidate(
            &[KnobChange {
                knob: id(GPU_PWR),
                value: 200,
            }],
            Instant::now(),
        )
        .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    let db = dir.path().join("history.db");
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store.save_baseline(true, &[], START_MS).unwrap();
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        seq,
        &[GPU_PWR],
        &[(GPU_PWR, 180)],
        &[(GPU_PWR, 200)],
    );
    s.gpu_power_return_failures = 2;
    store.save_session(&s).unwrap();

    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|req| {
        if req.purpose == Purpose::Decision {
            return Ok(decision_json(&[(GPU_PWR, 285)], &[], "try raise"));
        }
        good_model(req)
    }));
    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let (tx, _) = watch::channel(empty_status());
    let gate = IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
        Arc::new(FakeAwake::default()),
    );
    let exec = Executor::new(ExecutorParts {
        hwd: client.clone(),
        providers: provider_source(provider),
        bench: Box::new(ScriptedBench::new(vec![])),
        store: HistoryStore::open(&db).unwrap(),
        clock: clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(aituner_ai::Lang::En),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir.path())),
        cpu_use: None,
    });
    let mut h = spawn_executor(exec, clock);
    run_until(
        &mut h,
        |_| {
            HistoryStore::open(&db)
                .unwrap()
                .load_session()
                .unwrap()
                .is_some_and(|s| {
                    s.pending_rejections.iter().any(|r| {
                        matches!(
                            r,
                            Rejected::Action {
                                reason: RejectReason::GpuPowerLimitRaiseStopped,
                                ..
                            }
                        )
                    })
                })
        },
        Duration::from_secs(600),
    )
    .await;
    assert_eq!(hwd.sim.value(&id(GPU_PWR)), 180);
    assert_eq!(
        store
            .load_session()
            .unwrap()
            .unwrap()
            .gpu_power_return_failures,
        2
    );
    h.close().await;
}

/// Review fix (Important 2): a GPU-only `gpu.power_limit_w` trial failing with
/// a CPU-numbered MCE does not blame or step back any CPU core.
#[tokio::test]
async fn gpu_power_limit_trial_mce_with_cpu_number_does_not_blame_cpu_core() {
    const GPU_PWR: &str = "gpu.power_limit_w";
    let dir = tempfile::tempdir().unwrap();
    let hwd = start_sim_hwd(dir.path(), SimHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
        core.apply_candidate(
            &[
                KnobChange {
                    knob: id(GPU_PWR),
                    value: 200,
                },
                KnobChange {
                    knob: real_co_id(0),
                    value: -5,
                },
            ],
            Instant::now(),
        )
        .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    let db = dir.path().join("history.db");
    let store = HistoryStore::open(&db).unwrap();
    store
        .record_qualification("openrouter", "model", true, true, "ok", START_MS)
        .unwrap();
    store.save_baseline(true, &[], START_MS).unwrap();
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    store
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[GPU_PWR],
            &[(GPU_PWR, 285)],
            &[(GPU_PWR, 200)],
        ))
        .unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(FakeProvider::responder(|req| {
        if req.purpose == Purpose::Decision {
            return Ok(decision_json(&[], &[], "wait"));
        }
        good_model(req)
    }));
    let obs = aituner_brain::Observation {
        kernel_errors: vec![KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: START_MS + 1000,
            line: "mce on cpu 0".into(),
            cpu: Some(0),
        }],
        ..clean_observation(&BenchRun {
            phase_id: "p1".into(),
            kind: PatternKind::CpuAllCoreHeavy,
            cpu: None,
            period_ms: None,
            duration: Duration::from_secs(60),
            sampling: Duration::from_secs(1),
            metrics: Vec::new(),
            load: true,
        })
    };
    let (tx, _) = watch::channel(empty_status());
    let gate = IdleGate::new(
        Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
        Arc::new(FakeAwake::default()),
    );
    let exec = Executor::new(ExecutorParts {
        hwd: Arc::new(SocketHwdClient::new(&hwd.socket)),
        providers: provider_source(provider),
        bench: Box::new(ScriptedBench::new(vec![Ok(obs)])),
        store: HistoryStore::open(&db).unwrap(),
        clock: clock.clone(),
        gate: Some(gate),
        cfg: cfg_for(aituner_ai::Lang::En),
        status: tx,
        cores: cores(),
        pace: Arc::new(PaceSetting::open(dir.path())),
        cpu_use: None,
    });
    let mut h = spawn_executor(exec, clock);
    let check_store = HistoryStore::open(&db).unwrap();
    until(&mut h, |_| {
        check_store
            .load_session()
            .unwrap()
            .is_some_and(|s| s.trial.is_none())
    })
    .await;
    h.close().await;

    assert_eq!(hwd.sim.value(&real_co_id(0)), -5);
    let s = store.load_session().unwrap().unwrap();
    assert!(s.owed_step_backs.is_empty(), "{:?}", s.owed_step_backs);
    assert_eq!(s.gpu_power_return_failures, 1);
}

/// Review fix (Important 3a): a same-batch `co_recheck` trigger followed by
/// `UncleanBootAtLkg` still fetches knobs and blames the kept CO values.
#[tokio::test]
async fn unclean_boot_at_lkg_with_same_batch_co_recheck_trigger_blames_kept_values() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.phase_index = 1;
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.co_recheck = false;
    s.co_recheck_running = false;
    env.store().save_session(&s).unwrap();

    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    client.inject_event(EventKind::LkgOutOfRange {
        knob: id(REAL_PPT),
        lkg: 50,
    });
    client.inject_event(EventKind::UncleanBootAtLkg {
        lkg_is_factory: false,
    });
    let mut h = env.spawn(
        client,
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| {
        s.stage == Stage::Monitoring && !env.session().co_recheck
    })
    .await;
    h.close().await;

    assert!(real_lkg(&hwd, &co(0)).await > -10);
    assert!(
        env.trials().iter().any(|t| t.knob == real_co_id(0)
            && t.value == -10
            && t.outcome == TrialOutcome::Crashed)
    );
}

/// Review fix (Important 3b): if `hwd.knobs()` fails while reconciling an
/// `UncleanBootAtLkg` that needs knobs, `reconcile` blocks without advancing
/// `last_event_seq` or clearing `co_recheck`, then blames once knobs return.
#[tokio::test]
async fn unclean_boot_at_lkg_blocks_when_knobs_read_fails_without_losing_event() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &[REAL_PPT],
        r#"{"kind":"cpu_all_core_heavy","minutes":1}"#,
    ));
    s.phase_index = 1;
    s.last_event_seq = Some(seq);
    s.last_check_ms = START_MS;
    s.co_recheck = true;
    s.co_recheck_running = false;
    env.store().save_session(&s).unwrap();

    let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    client.inject_event(EventKind::UncleanBootAtLkg {
        lkg_is_factory: false,
    });
    client.set_failing("knobs", true);
    let mut h = env.spawn(
        client.clone(),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |st| {
        st.stage == Stage::Waiting && st.waiting == Some(aituner_schema::WaitReason::HwdUnavailable)
    })
    .await;
    let mid = env.session();
    assert_eq!(mid.last_event_seq, Some(seq));
    assert!(mid.co_recheck);

    // Re-inject the event (simulating event log still holding it) and recover.
    client.inject_event(EventKind::UncleanBootAtLkg {
        lkg_is_factory: false,
    });
    client.set_failing("knobs", false);
    until(&mut h, |st| {
        st.stage == Stage::Monitoring && !env.session().co_recheck
    })
    .await;
    h.close().await;

    assert!(real_lkg(&hwd, &co(0)).await > -10);
    assert!(
        env.trials().iter().any(|t| t.knob == real_co_id(0)
            && t.value == -10
            && t.outcome == TrialOutcome::Crashed)
    );
}

/// Review fix (Important 4a): mixed limit + CO trial where CO is at factory
/// (and nothing else is off factory) records CO as `Interrupted` and stops
/// limit trials.
#[tokio::test]
async fn mixed_limit_and_co_at_factory_stops_when_all_else_at_factory() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_PPT, 90)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT, &co(0)],
            &[(REAL_PPT, 1000), (&co(0), 0)],
            &[(REAL_PPT, 90), (&co(0), 0)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    let st = until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert!(st.limit_trials_stopped);
    assert!(env.session().limit_trials_stopped);
    let trials = env.trials();
    assert!(
        trials.iter().any(|t| t.knob == real_co_id(0)
            && t.value == 0
            && t.outcome == TrialOutcome::Interrupted),
        "{trials:?}"
    );
    assert!(
        !trials
            .iter()
            .any(|t| t.knob == real_co_id(0) && t.value == 0 && t.outcome == TrialOutcome::Crashed),
        "{trials:?}"
    );
}

/// Review fix (Important 4b): mixed limit + CO trial where the only off-factory
/// CO knob is being restored to factory (`0`) records it as `Interrupted` and
/// stops limit trials.
#[tokio::test]
async fn mixed_limit_and_co_restoring_only_off_factory_core_stops_at_factory() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_PPT, 90)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT, &co(0)],
            &[(REAL_PPT, 1000), (&co(0), 0)],
            &[(REAL_PPT, 90), (&co(0), -10)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    let st = until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert!(st.limit_trials_stopped);
    assert!(env.session().limit_trials_stopped);
    let trials = env.trials();
    assert!(
        trials.iter().any(|t| t.knob == real_co_id(0)
            && t.value == 0
            && t.outcome == TrialOutcome::Interrupted),
        "{trials:?}"
    );
}

/// Review fix (Important 4c): on crash 1 of a mixed limit + CO trial where
/// `core0` is kept at `-10` and the trial tests `-11`, `core0` is blamed at
/// `-11` and stepped back from `-10` to `-8` (target `-11 + 3`).
#[tokio::test]
async fn mixed_limit_and_co_crash_one_queues_margin_debt_when_trial_deeper() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (&co(1), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (&co(1), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT, &co(0)],
            &[(REAL_PPT, 1000), (&co(0), -11)],
            &[(REAL_PPT, 90), (&co(0), -10)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(0)).await, -8);
    assert_eq!(real_lkg(&hwd, &co(1)).await, -7);
    assert!(
        env.trials().iter().any(|t| t.knob == real_co_id(0)
            && t.value == -11
            && t.outcome == TrialOutcome::Crashed)
    );
}

/// Review fix (Important 4d): on crash 1 of a mixed limit + CO trial where
/// `core0` is kept at `-10` and the trial tests `-15`, target `-12` is not
/// safer than `-10`, so `core0` stays at `-10` (and is blamed at `-15`).
#[tokio::test]
async fn mixed_limit_and_co_crash_one_leaves_kept_when_trial_much_deeper() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_PPT, 90)]).await;
    known_fast(&env, &hwd, &[90]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_PPT, &co(0)],
            &[(REAL_PPT, 1000), (&co(0), -15)],
            &[(REAL_PPT, 90), (&co(0), -10)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, &co(0)).await, -10);
    assert!(
        env.trials().iter().any(|t| t.knob == real_co_id(0)
            && t.value == -15
            && t.outcome == TrialOutcome::Crashed)
    );
}

/// Review fix (R2-1): downward boost trial kept at 5600 lowered to 5575 (still
/// above factory 5550) with all CO at 0 steps boost back without tripping
/// `limit_trials_stopped`.
#[tokio::test]
async fn downward_boost_trial_to_5575_steps_boost_back_without_stopping() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5600)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_BOOST],
            &[(REAL_BOOST, 5575)],
            &[(REAL_BOOST, 5600)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    let st = until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert!(!st.limit_trials_stopped);
    assert!(!env.session().limit_trials_stopped);
    assert_eq!(env.session().limit_crash_streak, 1);
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
}

/// Review fix (R2-2): with CO off-factory, a downward boost trial from 5650 to
/// 5625 queues boost's margin step back on Crash 1 (5650 -> 5575) and factory
/// step back on Crash 2 (5575 -> 5550).
#[tokio::test]
async fn downward_boost_trial_with_co_off_factory_steps_boost_back_on_both_crashes() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(&co(0), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(&co(0), -10), (REAL_BOOST, 5600)]).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5625)]).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5650)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_BOOST],
            &[(REAL_BOOST, 5625)],
            &[(REAL_BOOST, 5650)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5575);
    assert_eq!(real_lkg(&hwd, &co(0)).await, -7);
    assert_eq!(env.session().limit_crash_streak, 1);

    // Crash 2 (without a passed limit trial in between) puts both straight to
    // factory even when the trial lowers boost from 5650 to 5625.
    let env2 = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd2 = setup_real_hwd(env2.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd2, &[(&co(0), -5), (REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd2, &[(&co(0), -10), (REAL_BOOST, 5600)]).await;
    keep_real_step(&hwd2, &[(REAL_BOOST, 5625)]).await;
    keep_real_step(&hwd2, &[(REAL_BOOST, 5650)]).await;
    let seq = hwd2.hwd.lock().await.status().last_event_seq;
    let mut s = make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        seq,
        &[REAL_BOOST],
        &[(REAL_BOOST, 5625)],
        &[(REAL_BOOST, 5650)],
    );
    s.limit_crash_streak = 1;
    env2.store().save_session(&s).unwrap();
    let bench = RealBench::new(hwd2.cpu.clone(), Some(env2.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env2.spawn(Arc::new(SocketHwdClient::new(&hwd2.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd2 = restart_real_hwd(hwd2, env2.dir.path(), RealHwdOptions::default()).await;
    let mut h = env2.spawn(
        Arc::new(SocketHwdClient::new(&hwd2.socket)),
        RealBench::new(hwd2.cpu.clone(), Some(env2.clock.clone())),
    );
    until(&mut h, |s| s.stage == Stage::Monitoring).await;
    h.close().await;

    assert_eq!(real_lkg(&hwd2, REAL_BOOST).await, 5550);
    assert_eq!(real_lkg(&hwd2, &co(0)).await, 0);
}

/// Review fix (R2-3): downward boost trial kept at 5600 lowered below factory
/// to 5400 with all CO at 0 treats 5400 as safer than factory and trips
/// `limit_trials_stopped`.
#[tokio::test]
async fn downward_boost_trial_below_factory_with_co_at_zero_stops_limit_trials() {
    let env = RealEnv::new(aituner_ai::Lang::En, finish_all_model);
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5575)]).await;
    keep_real_step(&hwd, &[(REAL_BOOST, 5600)]).await;
    let seq = hwd.hwd.lock().await.status().last_event_seq;
    env.store()
        .save_session(&make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            seq,
            &[REAL_BOOST],
            &[(REAL_BOOST, 5400)],
            &[(REAL_BOOST, 5600)],
        ))
        .unwrap();
    let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
    bench.fault_at(0, RunFault::Crash);
    let h = env.spawn(Arc::new(SocketHwdClient::new(&hwd.socket)), bench);
    assert_eq!(run_until_crash(h).await, ExecOutcome::MachineCrashed);

    let hwd = restart_real_hwd(hwd, env.dir.path(), RealHwdOptions::default()).await;
    let mut h = env.spawn(
        Arc::new(SocketHwdClient::new(&hwd.socket)),
        RealBench::new(hwd.cpu.clone(), Some(env.clock.clone())),
    );
    let st = until(&mut h, |s| s.limit_trials_stopped).await;
    let stepped = |t: &TrialRecord| t.outcome == TrialOutcome::SteppedBack;
    until(&mut h, |_| env.trials().iter().any(stepped)).await;
    h.close().await;

    assert!(st.limit_trials_stopped);
    assert!(env.session().limit_trials_stopped);
    // No trial would lower it any more.
    assert_eq!(real_lkg(&hwd, REAL_BOOST).await, 5550);
}
