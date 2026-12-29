//! The executor against an in-process daemon, a scripted model and a
//! scripted test bench.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{
    AiError, BoxFuture, CompletionRequest, ConsultContext, ConsultReason, EventBrief, PlanContext,
    Provider, Purpose, RejectReason, Rejected, TrialOutcome, TrialRecord, Usage,
};
use aituner_brain::{
    BenchError, BenchRun, BrainConfig, CancelToken, Clock, Command, ExecConfig, ExecOutcome,
    Executor, ExecutorParts, HistoryStore, HwdClient, IdleGate, Interrupt, LoadCrash, ManualClock,
    Observation, PaceSetting, PendingTrial, ProviderLookup, ProviderSource, Session,
    SocketHwdClient, TestBench,
};
use aituner_platform::{Activity, CpuUsage, KernelError, PhysicalCore};
use aituner_schema::{
    BrainStatus, CoolingEmergency, Goal, KnobChange, KnobId, PatternKind, Plan, Rejection, Stage,
    TestMode, WaitReason,
};
use tokio::sync::watch;

use crate::support::{
    Cooling, CountingHwd, ExecHarness, FAN, FakeActivity, FakeAwake, ScriptedBench, SimHwd,
    SimHwdOptions, clean_observation, restart_sim_hwd, run_until, spawn_executor, start_sim_hwd,
};

/// 2026-12-08 00:10 UTC, so that retries do not run into the next day.
pub(crate) const START_MS: u64 = 1_796_688_600_000;
pub(crate) const DAYS_30: Duration = Duration::from_secs(30 * 86_400);
pub(crate) const C0: &str = "cpu.co.core0";
/// Long enough in real time for an executor that does not wait to act.
pub(crate) const SETTLE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy)]
pub(crate) enum Key {
    Ready,
    Missing,
    Locked,
    NoModel,
}

pub(crate) type Answer = Result<String, AiError>;

pub(crate) fn plan_json(goal: Goal, mode: TestMode, after_minutes: u32) -> String {
    let goal = serde_json::to_string(&goal).unwrap();
    let mode = serde_json::to_string(&mode).unwrap();
    format!(
        r#"{{"schema":"aituner.plan/1","goal":{goal},"phases":[{{"id":"co","knobs":["{C0}"],
            "test":{{"mode":{mode},"patterns":[{{"kind":"cpu_all_core_heavy","minutes":1}}]}},
            "consult":{{"after_minutes":{after_minutes}}}}}]}}"#
    )
}

fn embedded<T: serde::de::DeserializeOwned>(request: &CompletionRequest) -> T {
    let text = &request.messages[1].content;
    let (_, json) = text.split_once("```json\n").expect("a json block");
    serde_json::from_str(json.trim_end_matches("\n```")).expect("a context")
}

pub(crate) fn context_of(request: &CompletionRequest) -> PlanContext {
    embedded(request)
}

pub(crate) fn consult_of(request: &CompletionRequest) -> ConsultContext {
    embedded(request)
}

/// A decision with `actions`, a JSON list, and whatever `extra` adds.
pub(crate) fn decision(actions: &str, extra: &str) -> String {
    format!(r#"{{"schema":"aituner.decision/1","explain":"because","actions":{actions}{extra}}}"#)
}

/// A decision that finishes every knob where it is. It ends the plan, after
/// which nothing more is scheduled and the executor comes to rest.
pub(crate) fn finish_all(request: &CompletionRequest) -> Answer {
    let context = consult_of(request);
    let done: Vec<String> = context
        .knobs
        .iter()
        .filter(|k| context.allowed_knobs.contains(&k.spec.id))
        .filter(|k| !context.done_knobs.contains(&k.spec.id))
        .map(|k| format!(r#"{{"knob":"{}","final":{}}}"#, k.spec.id, k.lkg))
        .collect();
    Ok(decision(
        "[]",
        &format!(r#","mark_done":[{}]"#, done.join(",")),
    ))
}

/// A model that proposes a plan fitting what it was asked and then finishes
/// it.
pub(crate) fn good_model(request: &CompletionRequest) -> Answer {
    if request.purpose == Purpose::Decision {
        return finish_all(request);
    }
    let context = context_of(request);
    Ok(plan_json(context.goal, context.test_mode, 30))
}

/// Answers the first consultation with `first`, everything else like
/// [`good_model`].
fn first_then_good_decision(first: String) -> FakeProvider {
    let first = Mutex::new(Some(first));
    FakeProvider::responder(move |request| {
        if request.purpose == Purpose::Decision
            && let Some(answer) = first.lock().unwrap().take()
        {
            return Ok(answer);
        }
        good_model(request)
    })
}

/// Answers `answers` in order, then like [`good_model`].
fn first_then_good(answers: Vec<Answer>) -> FakeProvider {
    let script = Mutex::new(std::collections::VecDeque::from(answers));
    FakeProvider::responder(move |request| {
        let next = script.lock().unwrap().pop_front();
        next.unwrap_or_else(|| good_model(request))
    })
}

fn nonsense() -> Answer {
    Ok("no plan here".into())
}

pub(crate) fn cores() -> Vec<PhysicalCore> {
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

pub(crate) fn config() -> ExecConfig {
    ExecConfig::from(&BrainConfig::default())
}

/// What stays when an executor is replaced: the daemon's directory, the
/// history, the clock and the model.
pub(crate) struct Rig {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) clock: Arc<ManualClock>,
    pub(crate) model: Arc<FakeProvider>,
    key: Arc<Mutex<Key>>,
    /// The pace the latest executor follows. Kept in the directory of the
    /// rig, so that a later executor finds it.
    pace: Mutex<Arc<PaceSetting>>,
}

pub(crate) struct Parts {
    pub(crate) cfg: ExecConfig,
    pub(crate) bench: Box<dyn TestBench>,
    pub(crate) gate: Option<IdleGate>,
    pub(crate) hwd: Arc<dyn HwdClient>,
    pub(crate) cores: Vec<PhysicalCore>,
    /// `None`: it cannot be told how much the computer is used.
    pub(crate) cpu_use: Option<Arc<dyn CpuUsage>>,
}

impl Rig {
    pub(crate) async fn new(model: FakeProvider) -> (Self, SimHwd) {
        Self::with_hardware(model, SimHwdOptions::default()).await
    }

    /// Like [`Rig::new`], on hardware set up by `options`. The model has
    /// passed its exam, so that what a test counts is what it is about.
    pub(crate) async fn with_hardware(
        model: FakeProvider,
        options: SimHwdOptions,
    ) -> (Self, SimHwd) {
        let (rig, hwd) = Self::unexamined(model, options).await;
        let cfg = config();
        rig.store()
            .record_qualification(
                &cfg.provider,
                &cfg.model,
                true,
                true,
                "kept for the test",
                START_MS,
            )
            .unwrap();
        (rig, hwd)
    }

    /// Like [`Rig::with_hardware`], but nothing is known of the model yet:
    /// the executor gives it the exam first.
    pub(crate) async fn unexamined(model: FakeProvider, options: SimHwdOptions) -> (Self, SimHwd) {
        let dir = tempfile::tempdir().unwrap();
        let hwd = start_sim_hwd(dir.path(), options).await;
        let rig = Self {
            dir,
            clock: Arc::new(ManualClock::new(START_MS)),
            model: Arc::new(model),
            key: Arc::new(Mutex::new(Key::Ready)),
            pace: Mutex::new(Arc::new(PaceSetting::in_memory())),
        };
        (rig, hwd)
    }

    pub(crate) fn set_key(&self, key: Key) {
        *self.key.lock().unwrap() = key;
    }

    pub(crate) fn db(&self) -> PathBuf {
        self.dir.path().join("history.db")
    }

    pub(crate) fn store(&self) -> HistoryStore {
        HistoryStore::open(&self.db()).unwrap()
    }

    pub(crate) fn session(&self) -> Session {
        self.store().load_session().unwrap().expect("a session")
    }

    pub(crate) fn parts(&self, hwd: &SimHwd) -> Parts {
        Parts {
            cfg: config(),
            bench: Box::new(ScriptedBench::new(Vec::new())),
            gate: None,
            hwd: Arc::new(SocketHwdClient::new(&hwd.socket)),
            cores: cores(),
            cpu_use: None,
        }
    }

    pub(crate) fn spawn(&self, parts: Parts) -> ExecHarness {
        let providers = self.providers();
        spawn_executor(self.executor(parts, providers), self.clock.clone())
    }

    /// The scripted model, behind whatever [`Rig::set_key`] says.
    pub(crate) fn providers(&self) -> ProviderSource {
        let (key, model) = (self.key.clone(), self.model.clone());
        let providers: ProviderSource = Arc::new(move || {
            let lookup = match *key.lock().unwrap() {
                Key::Ready => ProviderLookup::Ready(model.clone() as Arc<dyn Provider>),
                Key::Missing => ProviderLookup::NoKey,
                Key::Locked => ProviderLookup::KeyringUnavailable,
                Key::NoModel => ProviderLookup::NoModel,
            };
            Box::pin(async move { lookup })
        });
        providers
    }

    /// An executor that is not running yet.
    pub(crate) fn executor(&self, parts: Parts, providers: ProviderSource) -> Executor {
        let (status, _) = watch::channel(BrainStatus {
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
        });
        // Kept in the directory of the rig: the next executor finds it.
        let pace = Arc::new(PaceSetting::open(self.dir.path()));
        *self.pace.lock().unwrap() = pace.clone();
        Executor::new(ExecutorParts {
            hwd: parts.hwd,
            providers,
            bench: parts.bench,
            store: self.store(),
            clock: self.clock.clone(),
            gate: parts.gate,
            cfg: parts.cfg,
            status,
            cores: parts.cores,
            pace,
            cpu_use: parts.cpu_use,
        })
    }

    /// Keeps `pace` in the data directory, so that the next executor starts
    /// with it.
    pub(crate) fn pace_in_advance(&self, pace: aituner_schema::ConsultPace) {
        PaceSetting::open(self.dir.path()).set(pace).unwrap();
    }

    /// The pace setting of the latest executor.
    pub(crate) fn pace(&self) -> Arc<PaceSetting> {
        self.pace.lock().unwrap().clone()
    }

    pub(crate) fn requests(&self) -> usize {
        self.model.requests().len()
    }

    fn sent(&self, purpose: Purpose) -> Vec<CompletionRequest> {
        let mut requests = self.model.requests();
        requests.retain(|r| r.purpose == purpose);
        requests
    }

    /// How often a plan was asked for.
    pub(crate) fn plans(&self) -> usize {
        self.sent(Purpose::Plan).len()
    }

    /// What the `n`th request for a plan said.
    pub(crate) fn context(&self, n: usize) -> PlanContext {
        context_of(&self.sent(Purpose::Plan)[n])
    }

    /// What every consultation said, oldest first.
    pub(crate) fn consults(&self) -> Vec<ConsultContext> {
        self.sent(Purpose::Decision)
            .iter()
            .map(consult_of)
            .collect()
    }
}

pub(crate) const START: Command = Command::Start {
    goal: Goal::CoolQuiet,
    test_mode: TestMode::NormalUse,
};

const START_IDLE: Command = Command::Start {
    goal: Goal::CoolQuiet,
    test_mode: TestMode::IdleOnly,
};

pub(crate) async fn until(h: &mut ExecHarness, pred: impl Fn(&BrainStatus) -> bool) -> BrainStatus {
    run_until(h, pred, DAYS_30).await
}

pub(crate) async fn until_waiting(h: &mut ExecHarness, why: WaitReason) -> BrainStatus {
    until(h, |s| s.stage == Stage::Waiting && s.waiting == Some(why)).await
}

/// The rest the executor comes to once [`good_model`] finished its plan.
pub(crate) async fn until_planned(h: &mut ExecHarness) -> BrainStatus {
    until(h, |s| s.stage == Stage::Monitoring).await
}

pub(crate) async fn until_stopped(h: &mut ExecHarness) -> BrainStatus {
    until(h, |s| s.stage == Stage::Stopped).await
}

pub(crate) fn knob() -> KnobId {
    C0.parse().unwrap()
}

pub(crate) fn change(value: i32) -> Vec<KnobChange> {
    vec![KnobChange {
        knob: knob(),
        value,
    }]
}

/// A one-phase plan over `knobs`.
pub(crate) fn plan_over(knobs: &[&str]) -> Plan {
    let mut plan: Plan =
        serde_json::from_str(&plan_json(Goal::CoolQuiet, TestMode::NormalUse, 30)).unwrap();
    plan.phases[0].knobs = knobs.iter().map(|k| k.parse().unwrap()).collect();
    plan
}

/// A session as left behind in the middle of a trial.
fn session_with_trial(last_event_seq: u64) -> Session {
    Session {
        last_event_seq: Some(last_event_seq),
        trial: Some(PendingTrial {
            changes: change(-5),
            done_after: Vec::new(),
            base: [(knob(), 0)].into(),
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
            limit_factory: std::collections::BTreeMap::new(),
            max_slowdown_pct: None,
            retests_co: false,
            broken_attempts: 0,
            not_run: Default::default(),
            progress: Default::default(),
            returns: Default::default(),
            attempt: None,
        }),
        ..Session::new(Goal::CoolQuiet, TestMode::NormalUse)
    }
}

pub(crate) fn outcomes(rig: &Rig) -> Vec<(i32, TrialOutcome)> {
    let trials = rig.store().trials().unwrap();
    trials.iter().map(|t| (t.value, t.outcome)).collect()
}

#[tokio::test]
async fn a_locked_keyring_is_waited_for_and_tried_again() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Locked);
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::KeyringUnavailable).await;
    assert_eq!(rig.requests(), 0);

    // Unlocked by the user at some point: no new start is needed.
    rig.set_key(Key::Ready);
    until_planned(&mut h).await;
}

#[tokio::test]
async fn no_key_waits_and_reloads_on_start() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Missing);
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::NoApiKey).await;
    assert_eq!(rig.requests(), 0);

    rig.set_key(Key::Ready);
    h.send(START).await;

    let status = until_planned(&mut h).await;
    assert_eq!(rig.model.requests()[0].purpose, Purpose::Plan);
    assert_eq!(status.goal, Some(Goal::CoolQuiet));
    assert_eq!(status.test_mode, Some(TestMode::NormalUse));
    // The plan, the consultation on it and the one after its end.
    assert_eq!((status.calls_today, status.waiting), (3, None));
    assert!(status.month_cost_usd > 0.0);
    assert!(rig.session().plan.is_some());
    let first = &rig.consults()[0];
    assert_eq!(first.reasons, [ConsultReason::PhaseStart]);
    assert_eq!(first.phase.as_ref().unwrap().id, "co");
    assert!(first.events.is_empty());
}

#[tokio::test]
async fn nothing_happens_before_the_first_start() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    until_stopped(&mut h).await;
    h.send(Command::Stop).await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(rig.requests(), 0);
    assert_eq!(counting.count("set_goal"), 0);
    assert_eq!(h.close().await, ExecOutcome::Stopped);
}

#[tokio::test]
async fn empty_model_is_no_model() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::NoModel);
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;

    until_waiting(&mut h, WaitReason::NoModel).await;

    assert_eq!(rig.requests(), 0);
}

#[tokio::test]
async fn baseline_runs_three_patterns_then_asks_plan() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_planned(&mut h).await;

    let mut runs = runs.lock().unwrap().clone();
    runs.retain(|r| r.phase_id == "baseline");
    let asked: Vec<_> = runs.iter().map(|r| (r.kind, r.cpu)).collect();
    assert_eq!(
        asked,
        [
            (PatternKind::Idle, None),
            (PatternKind::CpuSingleCoreLight, Some(0)),
            (PatternKind::CpuAllCoreHeavy, None),
        ]
    );
    for run in &runs {
        // In normal use no synthetic load runs.
        assert!(!run.load);
        assert_eq!(run.duration, Duration::from_secs(60));
        assert!(run.metrics.is_empty());
    }
    let context = rig.context(0);
    assert_eq!(context.baseline.len(), 3);
    assert!(context.baseline_at_factory);
    assert_eq!((context.cpu_cores, context.has_gpu), (8, true));
    assert!(!context.knobs.is_empty());
}

#[tokio::test]
async fn baseline_reused_next_session() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_planned(&mut h).await;

    h.send(Command::Start {
        goal: Goal::CoolPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    until(&mut h, |_| rig.plans() == 2).await;

    assert_eq!(runs.lock().unwrap().len(), 3);
    let context = rig.context(1);
    assert_eq!(context.goal, Goal::CoolPerformance);
    assert_eq!(context.baseline.len(), 3);
    // Nothing of the dropped plan is left over.
    assert_eq!(context.reasons, [ConsultReason::GoalChanged]);
}

/// Its speeds are of other work than what is run now.
#[tokio::test]
async fn a_baseline_of_an_earlier_version_of_the_loads_is_measured_again() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_planned(&mut h).await;
    rusqlite::Connection::open(rig.db())
        .unwrap()
        .execute_batch("UPDATE baseline SET workload_version = 1;")
        .unwrap();

    h.send(Command::Start {
        goal: Goal::CoolPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    until(&mut h, |_| rig.plans() == 2).await;

    let runs = runs.lock().unwrap().clone();
    let baselines = runs.iter().filter(|r| r.phase_id == "baseline").count();
    assert_eq!(baselines, 6);
    assert_eq!(rig.context(1).baseline.len(), 3);
}

#[tokio::test]
async fn invalid_plan_twice_waits_on_lkg() {
    let (rig, hwd) = Rig::new(FakeProvider::scripted(vec![nonsense(), nonsense()])).await;
    let mut parts = rig.parts(&hwd);
    // Keeps the executor from asking again while the test looks.
    parts.cfg.max_invalid_answers = 1;
    let mut h = rig.spawn(parts);
    h.send(START).await;

    until(&mut h, |s| {
        s.waiting == Some(WaitReason::InvalidAnswer) && s.calls_today == 2
    })
    .await;

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(rig.store().call_failures().unwrap(), [None, None]);
    assert!(rig.session().plan.is_none());
}

#[tokio::test]
async fn plan_out_of_bounds_reasked_with_issues() {
    let early = plan_json(Goal::CoolQuiet, TestMode::NormalUse, 1);
    let (rig, hwd) = Rig::new(first_then_good(vec![Ok(early)])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let again = rig.model.requests()[1].messages.last().unwrap().clone();
    assert!(again.content.contains("after_minutes"), "{}", again.content);
    assert_eq!(rig.session().invalid_answers, 0);
}

#[tokio::test]
async fn plan_mode_mismatch_reasked() {
    let idle = plan_json(Goal::CoolQuiet, TestMode::IdleOnly, 30);
    let (rig, hwd) = Rig::new(first_then_good(vec![Ok(idle)])).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    assert_eq!(rig.plans(), 2);
    let again = rig.model.requests()[1].messages.last().unwrap().clone();
    assert!(again.content.contains("test mode"), "{}", again.content);
    let plan = rig.session().plan.unwrap();
    assert_eq!(plan.phases[0].test.mode, TestMode::NormalUse);
}

#[tokio::test]
async fn invalid_answer_limit_stops_until_start() {
    let bad = std::iter::repeat_with(nonsense).take(4).collect();
    let (rig, hwd) = Rig::new(first_then_good(bad)).await;
    let mut parts = rig.parts(&hwd);
    parts.cfg.max_invalid_answers = 2;
    let mut h = rig.spawn(parts);
    h.send(START).await;
    until(&mut h, |s| {
        rig.requests() == 4 && s.waiting == Some(WaitReason::InvalidAnswer)
    })
    .await;
    // Past the retry delay nothing more is asked.
    tokio::time::sleep(SETTLE).await;
    let clock = rig.clock.now_unix_ms();
    tokio::time::sleep(SETTLE).await;
    assert_eq!(rig.requests(), 4);
    assert_eq!(rig.clock.now_unix_ms(), clock, "the executor is not idle");
    assert!(clock >= START_MS + 30 * 60_000);

    h.send(START).await;

    until_planned(&mut h).await;
    assert_eq!(rig.plans(), 5);
}

#[tokio::test]
async fn call_limit_waits() {
    let (rig, hwd) = Rig::new(first_then_good(vec![nonsense(), nonsense()])).await;
    let mut parts = rig.parts(&hwd);
    parts.cfg.max_calls_per_day = 3;
    let mut h = rig.spawn(parts);
    h.send(START).await;

    let status = until_waiting(&mut h, WaitReason::CallLimit).await;
    assert_eq!(status.calls_today, 2);

    // The next UTC day brings a new allowance.
    until(&mut h, |_| rig.requests() == 3).await;
    assert!(rig.clock.now_unix_ms() >= START_MS - 600_000 + 86_400_000);
}

#[tokio::test]
async fn spent_budget_waits() {
    let (rig, hwd) = Rig::new(first_then_good(vec![nonsense(), nonsense()])).await;
    let mut parts = rig.parts(&hwd);
    parts.cfg.monthly_budget_usd = Some(0.002);
    let mut h = rig.spawn(parts);
    h.send(START).await;

    until_waiting(&mut h, WaitReason::BudgetExhausted).await;

    assert_eq!(rig.requests(), 2);
}

#[tokio::test]
async fn provider_errors_wait_by_kind() {
    let http = |status| AiError::Http {
        status,
        body: "x".into(),
    };
    for (error, why) in [
        (
            AiError::Unreachable("down".into()),
            WaitReason::NoConnection,
        ),
        (AiError::Timeout("slow".into()), WaitReason::NoConnection),
        (AiError::RateLimited, WaitReason::NoConnection),
        (http(503), WaitReason::NoConnection),
        (http(429), WaitReason::NoConnection),
        (AiError::Auth, WaitReason::ProviderRefused),
        (http(402), WaitReason::ProviderRefused),
        (AiError::BadResponse("x".into()), WaitReason::InvalidAnswer),
        (
            AiError::EmptyAnswer {
                usage: Usage {
                    prompt_tokens: 1,
                    completion_tokens: 0,
                    cost_usd: None,
                },
                model: "m".into(),
            },
            WaitReason::InvalidAnswer,
        ),
    ] {
        let (rig, hwd) = Rig::new(first_then_good(vec![Err(error.clone())])).await;
        let mut h = rig.spawn(rig.parts(&hwd));
        h.send(START).await;
        until_waiting(&mut h, why).await;
        let invalid = u32::from(why == WaitReason::InvalidAnswer);
        assert_eq!(rig.session().invalid_answers, invalid, "{error:?}");
        if why == WaitReason::ProviderRefused {
            tokio::time::sleep(SETTLE).await;
            assert_eq!(rig.requests(), 1, "asked again after {error:?}");
            h.send(START).await;
        }
        until_planned(&mut h).await;
        assert_eq!(rig.plans(), 2);
    }
}

#[tokio::test]
async fn mandatory_event_reaches_plan_context() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Missing);
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::NoApiKey).await;

    {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        core.apply_candidate(&change(-5), Instant::now()).unwrap();
        hwd.sim.set_metric("cpu.temp_c", 99.0);
        core.tick(Instant::now());
        hwd.sim.set_metric("cpu.temp_c", 50.0);
    }
    rig.set_key(Key::Ready);
    until_planned(&mut h).await;

    let context = rig.context(0);
    assert!(context.reasons.contains(&ConsultReason::Thermal));
    assert!(
        context
            .events
            .iter()
            .any(|e| matches!(e, EventBrief::ThermalTrip { .. })),
        "{:?}",
        context.events
    );
}

#[tokio::test]
async fn new_session_does_not_replay_old_events() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        core.apply_candidate(&change(-5), Instant::now()).unwrap();
        hwd.sim.set_metric("cpu.temp_c", 99.0);
        core.tick(Instant::now());
        hwd.sim.set_metric("cpu.temp_c", 50.0);
    }
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;

    let context = rig.context(0);
    assert!(context.reasons.is_empty(), "{:?}", context.reasons);
    assert!(context.events.is_empty(), "{:?}", context.events);
}

#[tokio::test]
async fn own_goal_change_not_a_reason() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Missing);
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::NoApiKey).await;
    // A second start sets the goal again, which hwd logs after the first
    // reading of its events.
    h.send(START).await;
    rig.set_key(Key::Ready);
    until_planned(&mut h).await;

    let context = rig.context(0);
    assert!(context.reasons.is_empty(), "{:?}", context.reasons);
    assert!(context.events.is_empty(), "{:?}", context.events);
}

#[tokio::test]
async fn leftover_candidate_reverted_on_start() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Missing);
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        core.status().last_event_seq
    };
    let client = SocketHwdClient::new(&hwd.socket);
    let candidate_id = client
        .apply_owned_candidate(change(-5), client.knobs().await.unwrap())
        .await
        .unwrap();
    // With a plan, a trial that stayed would be applied again at once.
    let mut session = Session {
        plan: Some(plan_over(&[C0])),
        last_consult_ms: START_MS,
        ..session_with_trial(seq)
    };
    session.trial.as_mut().unwrap().candidate_id = Some(candidate_id);
    rig.store().save_session(&session).unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));

    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    until_waiting(&mut h, WaitReason::NoApiKey).await;

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(hwd.sim.value(&knob()), 0);
    assert_eq!(counting.count("apply_candidate"), 0);
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Interrupted)]);
    assert_eq!(rig.session().trial, None);
}

#[tokio::test]
async fn failed_leftover_revert_keeps_ownership_for_retry() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Missing);
    let client = SocketHwdClient::new(&hwd.socket);
    client.set_goal(Goal::CoolQuiet).await.unwrap();
    let seq = client.status().await.unwrap().last_event_seq;
    let id = client
        .apply_owned_candidate(change(-5), client.knobs().await.unwrap())
        .await
        .unwrap();
    let mut session = session_with_trial(seq);
    let trial = session.trial.as_mut().unwrap();
    trial.candidate_id = Some(id.clone());
    trial.applied_ms = Some(START_MS);
    rig.store().save_session(&session).unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(client)));
    counting.set_failing("revert", true);
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    assert_eq!(rig.session().candidate_cleanup.unwrap().id, id);
    assert!(hwd.hwd.lock().await.status().candidate_active);
    counting.set_failing("revert", false);
    until_waiting(&mut h, WaitReason::NoApiKey).await;
    assert!(!hwd.hwd.lock().await.status().candidate_active);
}

#[tokio::test]
async fn manual_candidate_is_left_untouched_without_a_trial() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let client = SocketHwdClient::new(&hwd.socket);
    client.set_goal(Goal::CoolQuiet).await.unwrap();
    let seq = client.status().await.unwrap().last_event_seq;
    client.apply_candidate(change(-5)).await.unwrap();
    let mut session = session_with_trial(seq);
    session.trial = None;
    rig.store().save_session(&session).unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(client)));
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;
    assert!(hwd.hwd.lock().await.status().candidate_active);
    assert_eq!(hwd.sim.value(&knob()), -5);
    assert_eq!(counting.count("revert"), 0);
    assert_eq!(counting.count("apply_candidate"), 0);
}

/// Leaving highest-performance must lower what was raised, also while a
/// candidate the brain did not put on is being tried: by a new start, and by one
/// the daemon had not taken yet.
#[tokio::test]
async fn a_new_goal_reaches_the_daemon_past_the_candidate_of_somebody_else() {
    for left_pending in [false, true] {
        const BOOST: &str = "cpu.boost_override_mhz";
        let boost: KnobId = BOOST.parse().unwrap();
        let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
        let status = {
            let mut core = hwd.hwd.lock().await;
            core.set_goal(Goal::HighestPerformance).unwrap();
            let raised = [KnobChange {
                knob: boost.clone(),
                value: 25,
            }];
            core.apply_candidate(&raised, Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
            core.apply_candidate(&change(-5), Instant::now()).unwrap();
            core.status()
        };
        let mut session = session_with_trial(status.last_event_seq);
        session.trial = None;
        session.goal = Goal::HighestPerformance;
        if left_pending {
            session.goal = Goal::CoolQuiet;
            session.goal_pending = true;
            session.goal_pending_reset = Some(status.factory_reset_id);
        }
        rig.store().save_session(&session).unwrap();

        let mut h = rig.spawn(rig.parts(&hwd));
        if !left_pending {
            h.send(Command::Start {
                goal: Goal::CoolQuiet,
                test_mode: TestMode::NormalUse,
            })
            .await;
        }
        until(&mut h, |s| {
            s.stage == Stage::Monitoring && s.goal == Some(Goal::CoolQuiet)
        })
        .await;

        let core = hwd.hwd.lock().await;
        assert_eq!(core.status().goal, Some(Goal::CoolQuiet), "{left_pending}");
        assert_eq!(hwd.sim.value(&boost), 0, "{left_pending}");
        // The candidate of the other stays.
        assert!(core.status().candidate_active, "{left_pending}");
        assert_eq!(hwd.sim.value(&knob()), -5, "{left_pending}");
    }
}

#[tokio::test]
async fn mandatory_event_drops_resumed_trial() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        let seq = core.status().last_event_seq;
        core.apply_candidate(&change(-5), Instant::now()).unwrap();
        hwd.sim.set_metric("cpu.temp_c", 99.0);
        core.tick(Instant::now());
        hwd.sim.set_metric("cpu.temp_c", 50.0);
        seq
    };
    let session = Session {
        plan: Some(plan_over(&[C0])),
        last_consult_ms: START_MS,
        ..session_with_trial(seq)
    };
    rig.store().save_session(&session).unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));

    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    until_planned(&mut h).await;

    assert_eq!(counting.count("apply_candidate"), 0);
    assert!(rig.consults()[0].reasons.contains(&ConsultReason::Thermal));
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Thermal)]);
    assert_eq!(rig.session().trial, None);
}

#[tokio::test]
async fn crashed_candidate_is_recorded_once() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        let seq = core.status().last_event_seq;
        core.apply_candidate(&change(-5), Instant::now()).unwrap();
        seq
    };
    rig.store().save_session(&session_with_trial(seq)).unwrap();
    let hwd = restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await;

    let mut h = rig.spawn(rig.parts(&hwd));
    until_planned(&mut h).await;

    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Crashed)]);
    assert!(rig.context(0).reasons.contains(&ConsultReason::Crash));
    assert_eq!(rig.session().trial, None);
}

/// A daemon with core 1 kept at -10 and a candidate that moves core 0 away
/// from stability (0 to -5) and core 1 toward it (-10 to -8), which then
/// crashes the machine. Returns the daemon's event number before the apply.
async fn crash_with_one_value_toward_stability(rig: &Rig, hwd: SimHwd) -> (SimHwd, u64) {
    let c1: KnobId = "cpu.co.core1".parse().unwrap();
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        for value in [-5, -10] {
            let change = KnobChange {
                knob: c1.clone(),
                value,
            };
            core.apply_candidate(&[change], Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }
        let seq = core.status().last_event_seq;
        let both = [
            KnobChange {
                knob: knob(),
                value: -5,
            },
            KnobChange {
                knob: c1,
                value: -8,
            },
        ];
        core.apply_candidate(&both, Instant::now()).unwrap();
        seq
    };
    (
        restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await,
        seq,
    )
}

fn records_by_knob(rig: &Rig) -> Vec<(String, i32, TrialOutcome)> {
    let trials = rig.store().trials().unwrap();
    trials
        .iter()
        .map(|t| (t.knob.to_string(), t.value, t.outcome))
        .collect()
}

/// Only the value that moved away from stability can have crashed the
/// machine; the one that moved toward it is not blamed.
#[tokio::test]
async fn a_crash_blames_only_what_moved_away_from_stability() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let (hwd, seq) = crash_with_one_value_toward_stability(&rig, hwd).await;
    let mut session = session_with_trial(seq);
    let trial = session.trial.as_mut().unwrap();
    trial.changes.push(KnobChange {
        knob: "cpu.co.core1".parse().unwrap(),
        value: -8,
    });
    trial.base.insert("cpu.co.core1".parse().unwrap(), -10);
    rig.store().save_session(&session).unwrap();

    let mut h = rig.spawn(rig.parts(&hwd));
    until_planned(&mut h).await;

    assert_eq!(
        records_by_knob(&rig),
        [
            (C0.to_string(), -5, TrialOutcome::Crashed),
            ("cpu.co.core1".to_string(), -8, TrialOutcome::Interrupted),
        ]
    );
    assert_eq!(rig.session().trial, None);
}

/// Without the session's trial the kept values are the base.
#[tokio::test]
async fn a_crash_without_a_trial_is_blamed_against_what_is_kept() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let (hwd, seq) = crash_with_one_value_toward_stability(&rig, hwd).await;
    let session = Session {
        trial: None,
        ..session_with_trial(seq)
    };
    rig.store().save_session(&session).unwrap();

    let mut h = rig.spawn(rig.parts(&hwd));
    until_planned(&mut h).await;

    assert_eq!(
        records_by_knob(&rig),
        [
            (C0.to_string(), -5, TrialOutcome::Crashed),
            ("cpu.co.core1".to_string(), -8, TrialOutcome::Interrupted),
        ]
    );
}

#[tokio::test]
async fn hwd_factory_reset_stops_and_start_resumes() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;
    assert_eq!(h.close().await, ExecOutcome::Stopped);
    hwd.hwd.lock().await.factory_reset().unwrap();

    let mut h = rig.spawn(rig.parts(&hwd));
    until_stopped(&mut h).await;
    let session = rig.session();
    assert!(session.user_stopped && session.factory_reset_seen);
    assert!(hwd.hwd.lock().await.status().stopped);
    assert_eq!(rig.plans(), 1);

    h.send(START).await;

    until(&mut h, |s| rig.plans() == 2 && s.stage == Stage::Monitoring).await;
    assert!(!hwd.hwd.lock().await.status().stopped);
    assert!(!rig.session().factory_reset_seen);
}

/// The panel resets hwd while tuning is stopped, so hwd is never seen in its
/// stopped state: the start lifts it first.
#[tokio::test]
async fn factory_reset_while_stopped_drops_the_plan() {
    for restart in [false, true] {
        let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
        let mut h = rig.spawn(rig.parts(&hwd));
        h.send(START).await;
        until_planned(&mut h).await;
        h.send(Command::Stop).await;
        until_stopped(&mut h).await;
        if restart {
            // With some progress made, and the start queued at once.
            assert_eq!(h.close().await, ExecOutcome::Stopped);
            let session = Session {
                phase_index: 1,
                done_knobs: vec![knob()],
                next_consult_minutes: Some(10),
                ..rig.session()
            };
            rig.store().save_session(&session).unwrap();
            h = rig.spawn(rig.parts(&hwd));
        }
        hwd.hwd.lock().await.factory_reset().unwrap();
        // No plan can be asked for, so the dropped one stays to be seen.
        rig.set_key(Key::Missing);

        h.send(START).await;
        until_waiting(&mut h, WaitReason::NoApiKey).await;

        let session = rig.session();
        assert_eq!(session.plan, None, "restart: {restart}");
        assert_eq!(session.phase_index, 0);
        assert!(session.done_knobs.is_empty());
        assert_eq!(session.next_consult_minutes, None);
        assert!(!session.user_stopped);
        assert!(
            !session.pending_reasons.contains(&ConsultReason::PhaseStart),
            "{:?}",
            session.pending_reasons
        );
        rig.set_key(Key::Ready);
        until_planned(&mut h).await;
        assert_eq!(rig.plans(), 2);
    }
}

/// A brain that dies while taking a candidate back must not read the same
/// events again, or it would record their trials twice.
#[tokio::test]
async fn events_are_saved_before_the_leftover_candidate_is_reverted() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Missing);
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        let seq = core.status().last_event_seq;
        core.apply_candidate(&change(-5), Instant::now()).unwrap();
        hwd.sim.set_metric("cpu.temp_c", 99.0);
        core.tick(Instant::now());
        hwd.sim.set_metric("cpu.temp_c", 50.0);
        seq
    };
    let client = SocketHwdClient::new(&hwd.socket);
    let id = client
        .apply_owned_candidate(change(-3), client.knobs().await.unwrap())
        .await
        .unwrap();
    let last = client.status().await.unwrap().last_event_seq;
    let mut session = session_with_trial(seq);
    session.candidate_cleanup = Some(aituner_brain::store::CandidateCleanup {
        id: id.clone(),
        failure_note: None,
    });
    rig.store().save_session(&session).unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let stored = Arc::new(Mutex::new(None));
    let (seen, db) = (stored.clone(), rig.db());
    counting.on_call(
        "revert",
        Box::new(move || {
            let store = HistoryStore::open(&db).unwrap();
            *seen.lock().unwrap() = store.load_session().unwrap();
        }),
    );

    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    until_waiting(&mut h, WaitReason::NoApiKey).await;

    let stored = stored.lock().unwrap().clone().expect("a revert");
    assert_eq!(stored.last_event_seq, Some(last));
    assert_eq!(stored.candidate_cleanup.unwrap().id, id);
    assert!(stored.pending_reasons.contains(&ConsultReason::Thermal));
    assert!(!stored.pending_events.is_empty());
    assert_eq!(outcomes(&rig), [(-5, TrialOutcome::Thermal)]);
}

#[tokio::test]
async fn deferred_start_does_not_undo_later_factory_reset_after_restart() {
    for manual_resume in [false, true] {
        let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
        {
            let mut core = hwd.hwd.lock().await;
            core.set_goal(Goal::CoolPerformance).unwrap();
            core.apply_candidate(&change(-5), Instant::now()).unwrap();
        }
        rig.set_key(Key::Missing);
        // A daemon that does not take the goal leaves the start pending.
        let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
            &hwd.socket,
        ))));
        counting.set_failing("set_goal", true);
        let mut h = rig.spawn(Parts {
            hwd: counting,
            ..rig.parts(&hwd)
        });
        h.send(START).await;
        until_waiting(&mut h, WaitReason::HwdUnavailable).await;
        assert!(rig.session().goal_pending);
        assert!(hwd.hwd.lock().await.status().candidate_active);
        assert_eq!(h.close().await, ExecOutcome::Stopped);

        {
            let mut core = hwd.hwd.lock().await;
            core.factory_reset().unwrap();
            if manual_resume {
                core.set_goal(Goal::CoolPerformance).unwrap();
            }
        }
        let hwd = restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await;
        let mut h = rig.spawn(rig.parts(&hwd));
        until(&mut h, |s| {
            s.stage == Stage::Stopped || !rig.session().goal_pending
        })
        .await;
        let status = hwd.hwd.lock().await.status();
        assert_eq!(status.stopped, !manual_resume);
        assert_eq!(status.goal, Some(Goal::CoolPerformance));
        assert!(rig.session().user_stopped);
        assert!(!rig.session().goal_pending);

        h.send(START).await;
        until_waiting(&mut h, WaitReason::NoApiKey).await;
        let status = hwd.hwd.lock().await.status();
        assert!(!status.stopped);
        assert_eq!(status.goal, Some(Goal::CoolQuiet));
    }
}

#[tokio::test]
async fn reset_between_status_and_guarded_start_is_not_undone() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    hwd.hwd.lock().await.factory_reset().unwrap();
    rig.set_key(Key::Missing);
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let core = hwd.hwd.clone();
    let first = AtomicBool::new(true);
    counting.on_call(
        "set_goal",
        Box::new(move || {
            if first.swap(false, Ordering::SeqCst) {
                core.try_lock().unwrap().factory_reset().unwrap();
            }
        }),
    );
    let mut h = rig.spawn(Parts {
        hwd: counting,
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until(&mut h, |s| {
        s.waiting == Some(WaitReason::NoApiKey)
            || rig
                .store()
                .load_session()
                .unwrap()
                .is_some_and(|s| s.user_stopped)
    })
    .await;
    assert!(hwd.hwd.lock().await.status().stopped);
    assert!(rig.session().user_stopped);
}

#[tokio::test]
async fn failed_set_goal_is_retried_not_taken_as_factory_reset() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    hwd.hwd.lock().await.factory_reset().unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    counting.set_failing("set_goal", true);
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    assert!(!rig.session().user_stopped);

    counting.set_failing("set_goal", false);

    until_planned(&mut h).await;
    assert!(!hwd.hwd.lock().await.status().stopped);
}

#[tokio::test]
async fn unreachable_hwd_waits() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    counting.set_failing("status", true);
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_waiting(&mut h, WaitReason::HwdUnavailable).await;
    assert_eq!(rig.requests(), 0);

    counting.set_failing("status", false);

    until_planned(&mut h).await;
}

#[tokio::test]
async fn events_while_stopped_are_processed_after_start() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    rig.set_key(Key::Missing);
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_waiting(&mut h, WaitReason::NoApiKey).await;
    h.send(Command::Stop).await;
    until_stopped(&mut h).await;
    let hwd = restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await;

    rig.set_key(Key::Ready);
    h.send(START).await;
    until_planned(&mut h).await;

    assert!(rig.context(0).reasons.contains(&ConsultReason::Crash));
    drop(hwd);
}

#[tokio::test]
async fn user_stop_survives_hwd_outage_and_restart() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;
    h.send(Command::Stop).await;
    until_stopped(&mut h).await;

    let hwd = restart_sim_hwd(hwd, rig.dir.path(), SimHwdOptions::default()).await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(h.status.borrow().stage, Stage::Stopped);
    assert_eq!(h.close().await, ExecOutcome::Stopped);

    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    tokio::time::sleep(SETTLE).await;
    until_stopped(&mut h).await;
    assert_eq!(rig.plans(), 1);
    assert_eq!(counting.count("set_goal"), 0);
    assert!(rig.session().user_stopped);
}

#[tokio::test]
async fn start_with_new_mode_drops_plan() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    let mut h = rig.spawn(Parts {
        gate: Some(IdleGate::new(user, Arc::new(FakeAwake::default()))),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_planned(&mut h).await;
    // The same choice again keeps the plan.
    h.send(START).await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(rig.plans(), 1);

    h.send(START_IDLE).await;
    until(&mut h, |s| rig.plans() == 2 && s.stage == Stage::Monitoring).await;

    assert_eq!(rig.context(1).test_mode, TestMode::IdleOnly);
    assert!(rig.context(1).reasons.is_empty());
}

#[tokio::test]
async fn idle_only_without_a_gate_waits() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START_IDLE).await;

    until_waiting(&mut h, WaitReason::IdleUnsupported).await;

    assert_eq!(rig.requests(), 0);
}

#[tokio::test]
async fn idle_only_baseline_waits_for_the_user_to_leave() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let user = Arc::new(FakeActivity::new(Activity::Active));
    let awake = Arc::new(FakeAwake::default());
    let mut bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let held = Arc::new(Mutex::new(Vec::new()));
    let (seen, lock) = (held.clone(), awake.clone());
    bench.on_run(Box::new(move |_| seen.lock().unwrap().push(lock.held())));
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        gate: Some(IdleGate::new(user.clone(), awake.clone())),
        ..rig.parts(&hwd)
    });
    h.send(START_IDLE).await;
    until_waiting(&mut h, WaitReason::NotIdle).await;
    assert!(runs.lock().unwrap().is_empty());

    user.set(Activity::Idle { since_unix_ms: 1 });
    until_planned(&mut h).await;

    assert!(runs.lock().unwrap().iter().all(|r| r.load));
    assert_eq!(*held.lock().unwrap(), [1, 1, 1]);
    assert_eq!(awake.held(), 0);
}

/// A bench whose first run lasts until it is cancelled.
pub(crate) struct EndlessBench {
    pub(crate) started: Arc<AtomicBool>,
    pub(crate) cancelled: Arc<Mutex<Option<Interrupt>>>,
}

impl TestBench for EndlessBench {
    fn run<'a>(
        &'a mut self,
        run: &'a BenchRun,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Observation, BenchError>> {
        Box::pin(async move {
            self.started.store(true, Ordering::SeqCst);
            while !cancel.flag().load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            *self.cancelled.lock().unwrap() = cancel.reason();
            Ok(Observation {
                interrupted: cancel.reason(),
                ..clean_observation(run)
            })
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
async fn stop_cancels_a_running_test() {
    for close in [false, true] {
        let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
        let started = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(Mutex::new(None));
        let mut h = rig.spawn(Parts {
            bench: Box::new(EndlessBench {
                started: started.clone(),
                cancelled: cancelled.clone(),
            }),
            ..rig.parts(&hwd)
        });
        h.send(START).await;
        until(&mut h, |_| started.load(Ordering::SeqCst)).await;
        // A start does not cut a running test short.
        h.send(START).await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(*cancelled.lock().unwrap(), None);

        if close {
            assert_eq!(h.close().await, ExecOutcome::Stopped);
        } else {
            h.send(Command::Stop).await;
            until_stopped(&mut h).await;
            assert!(rig.session().user_stopped);
        }

        assert_eq!(*cancelled.lock().unwrap(), Some(Interrupt::Stopped));
        assert_eq!(rig.store().load_baseline().unwrap(), None);
        assert_eq!(rig.requests(), 0);
    }
}

/// What the first run of a script shows, the rest being clean.
fn cut_short(why: Interrupt) -> ScriptedBench {
    let run = BenchRun {
        phase_id: "baseline".into(),
        kind: PatternKind::Idle,
        cpu: None,
        period_ms: None,
        duration: Duration::from_secs(60),
        sampling: Duration::from_secs(2),
        metrics: Vec::new(),
        load: false,
    };
    ScriptedBench::new(vec![Ok(Observation {
        interrupted: Some(why),
        ..clean_observation(&run)
    })])
}

#[tokio::test]
async fn interrupted_baseline_starts_over() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let bench = cut_short(Interrupt::UserReturned);
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_planned(&mut h).await;

    assert_eq!(runs.lock().unwrap().len(), 4);
    assert_eq!(rig.context(0).baseline.len(), 3);
}

#[tokio::test]
async fn bench_failure_waits_without_asking() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let bench = ScriptedBench::new(vec![Err(BenchError::NeedsPeriod)]);
    let runs = bench.runs();
    let mut h = rig.spawn(Parts {
        bench: Box::new(bench),
        ..rig.parts(&hwd)
    });
    h.send(START).await;
    until_waiting(&mut h, WaitReason::BenchFailed).await;
    assert_eq!(rig.requests(), 0);

    until_planned(&mut h).await;

    assert_eq!(runs.lock().unwrap().len(), 4);
    assert!(rig.clock.now_unix_ms() >= START_MS + 30_000);
}

/// A crash of the load that shows as the user is back is still one.
#[tokio::test]
async fn a_baseline_load_that_crashed_waits_also_when_the_user_is_back() {
    for interrupted in [None, Some(Interrupt::UserReturned)] {
        let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
        let run = BenchRun {
            phase_id: "baseline".into(),
            kind: PatternKind::CpuAllCoreHeavy,
            cpu: None,
            period_ms: None,
            duration: Duration::from_secs(60),
            sampling: Duration::from_secs(2),
            metrics: Vec::new(),
            load: true,
        };
        let bench = ScriptedBench::new(vec![Ok(Observation {
            load_crash: Some(LoadCrash { cpu: None }),
            interrupted,
            ..clean_observation(&run)
        })]);
        let runs = bench.runs();
        let awake = Arc::new(FakeAwake::default());
        let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
        let mut h = rig.spawn(Parts {
            gate: Some(IdleGate::new(user, awake.clone())),
            bench: Box::new(bench),
            ..rig.parts(&hwd)
        });
        h.send(START_IDLE).await;
        until_waiting(&mut h, WaitReason::BenchFailed).await;
        assert_eq!((awake.taken(), awake.held()), (1, 0), "{interrupted:?}");
        assert_eq!(rig.requests(), 0, "{interrupted:?}");
        until_planned(&mut h).await;
        assert_eq!(runs.lock().unwrap().len(), 4, "{interrupted:?}");
        assert_eq!(rig.context(0).baseline.len(), 3, "{interrupted:?}");
    }
}

/// Runs an executor whose first test run takes the machine down.
async fn run_into_a_crash(rig: &Rig, parts: Parts, start: bool) {
    let h = rig.spawn(Parts {
        bench: Box::new(cut_short(Interrupt::Crashed)),
        ..parts
    });
    if start {
        h.send(START).await;
    }
    // The channel stays open: only the crash may end the executor.
    let ExecHarness { commands, task, .. } = h;
    let outcome = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap();
    drop(commands);
    assert_eq!(outcome, ExecOutcome::MachineCrashed);
}

#[tokio::test]
async fn crash_under_test_ends_the_executor_without_writing() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let parts = Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    };

    run_into_a_crash(&rig, parts, true).await;

    for method in ["apply_candidate", "promote", "revert", "mark_failed"] {
        assert_eq!(counting.count(method), 0, "{method}");
    }
    assert_eq!(rig.store().load_baseline().unwrap(), None);
    assert_eq!(rig.requests(), 0);
}

#[tokio::test]
async fn crash_returns_without_hwd_calls() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        core.status().last_event_seq
    };
    let session = Session {
        plan: Some(plan_over(&[C0])),
        last_consult_ms: START_MS,
        ..session_with_trial(seq)
    };
    rig.store().save_session(&session).unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));
    let parts = Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    };

    run_into_a_crash(&rig, parts, false).await;

    assert_eq!(counting.count("apply_candidate"), 1);
    for method in ["promote", "revert", "mark_failed"] {
        assert_eq!(counting.count(method), 0, "{method}");
    }
    assert!(hwd.hwd.lock().await.status().candidate_active);
    assert!(outcomes(&rig).is_empty());
    assert!(rig.store().windows_since(0, 10).unwrap().is_empty());
    // Kept so that the log can be read for it after the reboot.
    assert_eq!(rig.session().trial.unwrap().applied_ms, Some(START_MS));
}

#[tokio::test]
async fn closing_the_channel_takes_the_candidate_back() {
    let (rig, hwd) = Rig::new(FakeProvider::responder(good_model)).await;
    let client = SocketHwdClient::new(&hwd.socket);
    client.set_goal(Goal::CoolQuiet).await.unwrap();
    let mut session = session_with_trial(client.status().await.unwrap().last_event_seq);
    let id = client
        .apply_owned_candidate(change(-5), client.knobs().await.unwrap())
        .await
        .unwrap();
    session.trial.as_mut().unwrap().candidate_id = Some(id);
    rig.store().save_session(&session).unwrap();
    let h = rig.spawn(rig.parts(&hwd));

    assert_eq!(h.close().await, ExecOutcome::Stopped);

    assert!(!hwd.hwd.lock().await.status().candidate_active);
    assert!(!rig.session().user_stopped);
    assert_eq!(rig.session().trial.unwrap().candidate_id, None);
}

#[test]
fn exec_config_follows_the_brain_config() {
    let exec = config();
    assert_eq!(exec.baseline, Duration::from_secs(60));
    assert_eq!(exec.budget_recheck, Duration::from_secs(3600));
    assert_eq!(exec.no_key_retry, Duration::from_secs(60));
    assert_eq!((exec.max_calls_per_day, exec.max_invalid_answers), (48, 3));
}

fn fan() -> KnobId {
    FAN.parse().unwrap()
}

fn fan_change(value: i32) -> Vec<KnobChange> {
    vec![KnobChange { knob: fan(), value }]
}

async fn cooled_rig(model: FakeProvider) -> (Rig, SimHwd, Cooling) {
    let cooling = Cooling::default();
    let options = SimHwdOptions {
        cooling: Some(cooling.clone()),
        ..SimHwdOptions::default()
    };
    let (rig, hwd) = Rig::with_hardware(model, options).await;
    (rig, hwd, cooling)
}

fn restored(emergency: CoolingEmergency, events: &[EventBrief]) -> bool {
    events.iter().any(|e| {
        matches!(e, EventBrief::CoolingRestored { knobs, emergency: why, .. }
            if *why == emergency && knobs == &[fan()])
    })
}

fn tripped_at(values: &[i32], events: &[EventBrief]) -> bool {
    events.iter().any(|e| {
        matches!(e, EventBrief::ThermalTrip { cooling, .. }
            if cooling.get(&fan()).is_some_and(|v| v == values))
    })
}

fn overheated(history: &[TrialRecord]) -> Vec<i32> {
    history
        .iter()
        .filter(|t| t.knob == fan() && t.outcome == TrialOutcome::Overheated)
        .map(|t| t.value)
        .collect()
}

/// The fan is slowed and kept while the brain only watches, so no trial of
/// its own is running when the sensor goes wrong.
async fn monitoring_on_a_slow_fan(
    wrong: impl FnOnce(&Cooling, &mut aituner_hwd::core::Hwd),
) -> ConsultContext {
    let (rig, hwd, cooling) = cooled_rig(FakeProvider::responder(good_model)).await;
    let mut h = rig.spawn(rig.parts(&hwd));
    h.send(START).await;
    until_planned(&mut h).await;
    let before = rig.consults().len();
    {
        let mut core = hwd.hwd.lock().await;
        core.apply_candidate(&fan_change(120), Instant::now())
            .unwrap();
        core.promote_candidate(Instant::now()).unwrap();
        wrong(&cooling, &mut core);
        cooling.set_temp(50.0);
        cooling.set_readable(true);
    }
    until(&mut h, |_| rig.consults().len() > before).await;
    rig.consults().swap_remove(before)
}

#[tokio::test]
async fn an_overheat_without_a_trial_reaches_the_next_consultation() {
    let context = monitoring_on_a_slow_fan(|cooling, core| {
        cooling.set_temp(98.0);
        core.tick(Instant::now());
    })
    .await;

    assert!(context.reasons.contains(&ConsultReason::Thermal));
    assert!(tripped_at(&[120], &context.events), "{:?}", context.events);
    assert!(
        restored(CoolingEmergency::Overheat, &context.events),
        "{:?}",
        context.events
    );
    assert_eq!(overheated(&context.history), [120]);
    let fan = context.knobs.iter().find(|k| k.spec.id == fan()).unwrap();
    assert_eq!((fan.factory, fan.lkg), (150, 150));
}

#[tokio::test]
async fn an_unreadable_sensor_restore_reaches_the_next_consultation() {
    let context = monitoring_on_a_slow_fan(|cooling, core| {
        cooling.set_readable(false);
        for _ in 0..3 {
            core.tick(Instant::now());
        }
    })
    .await;

    assert!(context.reasons.contains(&ConsultReason::ErrorEvent));
    assert!(
        restored(CoolingEmergency::TemperatureUnreadable, &context.events),
        "{:?}",
        context.events
    );
    assert!(overheated(&context.history).is_empty());
}

#[tokio::test]
async fn an_overheated_fan_trial_is_told_and_not_repeated() {
    let again = decision(&format!(r#"[{{"knob":"{FAN}","value":100}}]"#), "");
    let (rig, hwd, cooling) = cooled_rig(first_then_good_decision(again)).await;
    let seq = {
        let mut core = hwd.hwd.lock().await;
        core.set_goal(Goal::CoolQuiet).unwrap();
        let seq = core.status().last_event_seq;
        core.apply_candidate(&fan_change(100), Instant::now())
            .unwrap();
        cooling.set_temp(98.0);
        core.tick(Instant::now());
        cooling.set_temp(50.0);
        seq
    };
    let mut session = Session {
        plan: Some(plan_over(&[C0, FAN])),
        last_consult_ms: START_MS,
        ..session_with_trial(seq)
    };
    let trial = session.trial.as_mut().unwrap();
    trial.changes = fan_change(100);
    trial.base = [(fan(), 150)].into();
    rig.store().save_session(&session).unwrap();
    let counting = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
        &hwd.socket,
    ))));

    let mut h = rig.spawn(Parts {
        hwd: counting.clone(),
        ..rig.parts(&hwd)
    });
    until(&mut h, |_| rig.consults().len() >= 2).await;

    let first = &rig.consults()[0];
    assert!(first.reasons.contains(&ConsultReason::Thermal));
    assert!(tripped_at(&[100], &first.events), "{:?}", first.events);
    assert!(restored(CoolingEmergency::Overheat, &first.events));
    assert_eq!(overheated(&first.history), [100]);
    let second = &rig.consults()[1];
    assert!(
        second.rejections.iter().any(|r| matches!(r,
            Rejected::Action { knob, value: 100, reason: RejectReason::Limit {
                rejection: Rejection::MarginTooSmall { .. } } } if knob == &fan())),
        "{:?}",
        second.rejections
    );
    assert_eq!(counting.count("apply_candidate"), 0);
}
