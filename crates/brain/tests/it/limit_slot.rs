//! A limit trial waits in its own slot and runs under the program's loads
//! while the user is away, or when the user asks for the test.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{
    AiError, CompletionRequest, ConsultContext, ConsultReason, Purpose, RejectReason, Rejected,
    TrialOutcome,
};
use aituner_brain::{
    Clock, Command, Executor, ExecutorParts, IdleGate, Interrupt, OwedStepBack, PaceSetting,
    PendingTrial, Session, SocketHwdClient,
};
use aituner_platform::{Activity, CpuUsage, KernelError, KernelErrorKind};
use aituner_schema::{EventKind, Goal, KnobChange, KnobId, PatternKind, TestMode, WaitReason};
use tokio::sync::watch;

use crate::executor::{START_MS, cores, good_model};
use crate::limit_blame::*;
use crate::support::{
    Cooling, CountingHwd, ExecHarness, FAN, FakeActivity, FakeAwake, REAL_PPT, REAL_TDC, RealBench,
    RealHwd, RealHwdOptions, RunFault, known_reference_of, start_real_hwd,
};

pub(crate) const EN: aituner_ai::Lang = aituner_ai::Lang::En;
pub(crate) const ALL_CORE: &str = r#"{"kind":"cpu_all_core_heavy","minutes":1}"#;
pub(crate) const IDLE: Activity = Activity::Idle { since_unix_ms: 1 };
pub(crate) const BOTH_MODES: [TestMode; 2] = [TestMode::NormalUse, TestMode::IdleOnly];

/// A model that gives `answers` in turn and proposes nothing after them.
pub(crate) fn scripted(
    answers: Vec<String>,
) -> impl Fn(&CompletionRequest) -> Result<String, AiError> + Send + Sync + 'static {
    let answers = Mutex::new(VecDeque::from(answers));
    move |req| {
        if req.purpose != Purpose::Decision {
            return good_model(req);
        }
        let next = answers.lock().unwrap().pop_front();
        Ok(next.unwrap_or_else(|| decision_json(&[], &[], "wait")))
    }
}

pub(crate) fn propose(actions: &[(&str, i32)]) -> String {
    decision_json(actions, &[], "try")
}

pub(crate) fn change(knob: &str, value: i32) -> KnobChange {
    KnobChange {
        knob: id(knob),
        value,
    }
}

pub(crate) struct Scene {
    pub(crate) env: RealEnv,
    pub(crate) hwd: RealHwd,
    pub(crate) client: Arc<CountingHwd>,
    pub(crate) bench: RealBench,
    pub(crate) user: Arc<FakeActivity>,
    /// The request that keeps the computer awake during a test.
    pub(crate) awake: Arc<FakeAwake>,
    /// What tells of the user, where not `user`.
    pub(crate) source: Option<Arc<dyn aituner_brain::ActivitySource>>,
    /// What answers that request, where not `awake`.
    pub(crate) lock: Option<Arc<dyn aituner_brain::AwakeLock>>,
    /// What hands out the model, where not the provider of `env`.
    pub(crate) models: Option<aituner_brain::ProviderSource>,
    /// Whether the brain can tell when the user is away.
    pub(crate) gate: bool,
    pub(crate) mode: TestMode,
    /// What tells the use of the cores, where the computer can.
    pub(crate) cpu_use: Option<Arc<dyn CpuUsage>>,
    /// What the brain waits by, where time brings the user with it.
    pub(crate) time: Option<Arc<dyn Clock>>,
    /// Length of each run of the re-test, where not a minute.
    pub(crate) retest: Option<Duration>,
    /// The time between two looks for errors, where not that of [`cfg_for`].
    pub(crate) looks: Option<Duration>,
    /// The cores that the brain knows of.
    pub(crate) layout: Vec<aituner_platform::PhysicalCore>,
}

impl Scene {
    /// Real hardware, a user at the computer and a phase over `knobs` that is
    /// about to be asked about.
    pub(crate) async fn new(mode: TestMode, knobs: &[&str], answers: Vec<String>) -> Self {
        let env = RealEnv::new(EN, scripted(answers));
        let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
        Self::on(env, hwd, mode, knobs).await
    }

    /// [`Scene::new`] on a computer that also has a fan curve point.
    pub(crate) async fn with_fan(mode: TestMode, knobs: &[&str], answers: Vec<String>) -> Self {
        let env = RealEnv::new(EN, scripted(answers));
        let opts = RealHwdOptions {
            cooling: Some(Cooling::default()),
            ..RealHwdOptions::default()
        };
        let hwd = start_real_hwd(env.dir.path(), opts).await;
        {
            let mut core = hwd.hwd.lock().await;
            core.accept_risk(aituner_schema::RISK_TEXT_VERSION, std::time::Instant::now())
                .unwrap();
            core.set_goal(Goal::HighestPerformance).unwrap();
        }
        Self::on(env, hwd, mode, knobs).await
    }

    pub(crate) async fn on(env: RealEnv, hwd: RealHwd, mode: TestMode, knobs: &[&str]) -> Self {
        let scene = Self::unstarted(env, hwd, mode);
        let mut session = scene.session(knobs, ALL_CORE).await;
        session.pending_reasons = vec![ConsultReason::PhaseStart];
        scene.save(&session);
        scene
    }

    /// A scene with nothing saved: the brain learns of the user's choice by
    /// its start command.
    pub(crate) fn unstarted(env: RealEnv, hwd: RealHwd, mode: TestMode) -> Self {
        let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
            &hwd.socket,
        ))));
        client.follow_clock(env.clock.clone());
        let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
        Self {
            env,
            hwd,
            client,
            bench,
            user: Arc::new(FakeActivity::new(Activity::Active)),
            awake: Arc::default(),
            source: None,
            lock: None,
            models: None,
            gate: true,
            mode,
            cpu_use: None,
            time: None,
            retest: None,
            looks: None,
            layout: cores(),
        }
    }

    /// A session with a plan over `knobs` that runs `pattern`, caught up with
    /// the daemon's events.
    pub(crate) async fn session(&self, knobs: &[&str], pattern: &str) -> Session {
        let mut s = Session::new(Goal::HighestPerformance, self.mode);
        s.plan = Some(plan_with(
            Goal::HighestPerformance,
            self.mode,
            knobs,
            pattern,
        ));
        s.last_event_seq = Some(self.hwd.hwd.lock().await.status().last_event_seq);
        s.last_check_ms = START_MS;
        s.last_look_ms = START_MS;
        s.last_consult_ms = START_MS;
        s.speed.reference = Some(known_reference_of(&self.hwd).await);
        s
    }

    pub(crate) fn save(&self, session: &Session) {
        self.env.store().save_session(session).unwrap();
    }

    pub(crate) fn spawn(&self) -> ExecHarness {
        crate::support::spawn_executor(self.executor(), self.env.clock.clone())
    }

    pub(crate) fn executor(&self) -> Executor {
        let (tx, _) = watch::channel(empty_status());
        let source = self.source.clone().unwrap_or(self.user.clone());
        let lock = self.lock.clone().unwrap_or(self.awake.clone());
        let gate = self.gate.then(|| IdleGate::new(source, lock));
        let mut cfg = cfg_for(self.env.lang);
        cfg.co_recheck = self.retest.unwrap_or(cfg.co_recheck);
        cfg.monitor_interval = self.looks.unwrap_or(cfg.monitor_interval);
        let model = provider_source(self.env.provider.clone());
        let clock: Arc<dyn Clock> = match &self.time {
            Some(clock) => clock.clone(),
            None => self.env.clock.clone(),
        };
        Executor::new(ExecutorParts {
            hwd: self.client.clone(),
            providers: self.models.clone().unwrap_or(model),
            bench: Box::new(self.bench.clone()),
            store: self.env.store(),
            clock,
            gate,
            cfg,
            status: tx,
            cores: self.layout.clone(),
            pace: Arc::new(PaceSetting::open(self.env.dir.path())),
            cpu_use: self.cpu_use.clone(),
        })
    }

    pub(crate) fn away(&self) {
        self.user.set(IDLE);
    }

    pub(crate) fn back(&self) {
        self.user.set(Activity::Active);
    }

    pub(crate) fn applies(&self) -> usize {
        self.client.count("apply_candidate")
    }

    pub(crate) fn waiting(&self) -> Option<PendingTrial> {
        self.env.session().load_trial
    }

    pub(crate) fn waiting_changes(&self) -> Option<Vec<KnobChange>> {
        self.waiting().map(|t| t.changes)
    }

    pub(crate) fn outcomes(&self, knob: &str, value: i32) -> Vec<TrialOutcome> {
        self.env
            .trials()
            .iter()
            .filter(|t| t.knob == id(knob) && t.value == value)
            .map(|t| t.outcome)
            .collect()
    }

    pub(crate) fn passed(&self, knob: &str, value: i32) -> bool {
        self.outcomes(knob, value).contains(&TrialOutcome::Passed)
    }

    pub(crate) async fn lkg(&self, knob: &str) -> i32 {
        real_lkg(&self.hwd, knob).await
    }
}

/// Lets `d` of simulated time pass.
/// Every ten minutes have the time limit of [`wait_for`] to themselves, so that
/// a long time also passes on a busy computer.
pub(crate) async fn pass_time(h: &ExecHarness, d: Duration) {
    let mut at = h.clock.now_unix_ms();
    let end = at + u64::try_from(d.as_millis()).unwrap();
    while at < end {
        at = end.min(at + 600_000);
        wait_for(|| h.clock.now_unix_ms() >= at).await;
    }
}

#[track_caller]
pub(crate) fn wait_for(mut pred: impl FnMut() -> bool) -> impl Future<Output = ()> {
    let at = std::panic::Location::caller();
    async move {
        let met = async {
            while !pred() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let in_time = tokio::time::timeout(Duration::from_secs(10), met).await;
        assert!(in_time.is_ok(), "condition not met in time at {at}");
    }
}

pub(crate) const HOUR: Duration = Duration::from_secs(3600);

// Waiting for the computer to be idle.

#[tokio::test]
async fn a_limit_trial_is_never_applied_while_the_user_is_at_the_computer() {
    for mode in BOTH_MODES {
        let scene = Scene::new(mode, &[REAL_PPT], vec![propose(&[(REAL_PPT, 900)])]).await;
        let h = scene.spawn();
        pass_time(&h, 8 * HOUR).await;
        h.close().await;
        assert_eq!(scene.applies(), 0, "{mode:?}");
        assert_eq!(
            scene.waiting_changes(),
            Some(vec![change(REAL_PPT, 900)]),
            "{mode:?}"
        );
        assert!(scene.env.session().trial.is_none(), "{mode:?}");
        assert!(scene.env.trials().is_empty(), "{mode:?}");
        assert!(scene.bench.runs().iter().all(|r| !r.load), "{mode:?}");
    }
}

#[tokio::test]
async fn a_waiting_limit_trial_starts_when_the_computer_goes_idle() {
    for mode in BOTH_MODES {
        let scene = Scene::new(mode, &[REAL_PPT], vec![propose(&[(REAL_PPT, 900)])]).await;
        let h = scene.spawn();
        pass_time(&h, HOUR).await;
        assert_eq!(scene.applies(), 0, "{mode:?}");
        let before = scene.bench.runs().len();
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        assert_eq!(scene.applies(), 1, "{mode:?}");
        assert_eq!(scene.waiting(), None, "{mode:?}");
        assert_eq!(scene.lkg(REAL_PPT).await, 900, "{mode:?}");
        let loaded: Vec<_> = scene.bench.runs()[before..]
            .iter()
            .filter(|r| r.load)
            .map(|r| r.kind)
            .collect();
        assert_eq!(
            loaded,
            // The runs that measure the speed, then the pattern of the phase.
            [
                PatternKind::CpuAllCoreHeavy,
                PatternKind::CpuAllCoreHeavy,
                PatternKind::CpuSingleCoreLight,
                PatternKind::CpuAllCoreHeavy
            ],
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn the_waiting_trial_keeps_what_the_decision_accepts_as_slowdown() {
    let answer =
        propose(&[(REAL_PPT, 900)]).replace(r#""explain""#, r#""max_slowdown_pct":10,"explain""#);
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], vec![answer]).await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.close().await;
    let stored = scene.waiting().map(|t| t.max_slowdown_pct);
    assert_eq!(stored, Some(Some(10)));
}

// A trial saved by the previous version.

pub(crate) fn saved_limit_trial() -> PendingTrial {
    make_trial_session(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        0,
        &[],
        &[(REAL_PPT, 900)],
        &[(REAL_PPT, 1000)],
    )
    .trial
    .unwrap()
}

#[tokio::test]
async fn a_saved_limit_trial_goes_to_the_slot_before_anything_is_applied() {
    for (mode, deferred) in [
        (TestMode::NormalUse, false),
        (TestMode::NormalUse, true),
        (TestMode::IdleOnly, false),
    ] {
        let scene = Scene::new(mode, &[REAL_PPT], Vec::new()).await;
        let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
        if deferred {
            session.deferred_trial = Some(saved_limit_trial());
        } else {
            session.trial = Some(saved_limit_trial());
        }
        scene.save(&session);
        let h = scene.spawn();
        pass_time(&h, HOUR).await;
        h.close().await;
        let case = format!("{mode:?} deferred={deferred}");
        assert_eq!(scene.applies(), 0, "{case}");
        assert_eq!(
            scene.waiting_changes(),
            Some(vec![change(REAL_PPT, 900)]),
            "{case}"
        );
        let session = scene.env.session();
        assert!(session.trial.is_none(), "{case}");
        assert!(session.deferred_trial.is_none(), "{case}");
    }
}

// Waiting costs no consultation.

#[tokio::test]
async fn nothing_is_asked_while_every_open_knob_of_the_phase_waits() {
    for mode in BOTH_MODES {
        let scene = Scene::new(mode, &[REAL_PPT], vec![propose(&[(REAL_PPT, 900)])]).await;
        let h = scene.spawn();
        pass_time(&h, 8 * HOUR).await;
        h.close().await;
        assert_eq!(scene.env.consults().len(), 1, "{mode:?}");
    }
}

#[tokio::test]
async fn the_users_pace_applies_while_another_knob_of_the_phase_is_open() {
    let knobs = [REAL_PPT, &co(0)];
    for (mode, asked) in [(TestMode::NormalUse, true), (TestMode::IdleOnly, false)] {
        let scene = Scene::new(mode, &knobs, vec![propose(&[(REAL_PPT, 900)])]).await;
        let h = scene.spawn();
        pass_time(&h, 8 * HOUR).await;
        h.close().await;
        assert_eq!(scene.env.consults().len() > 1, asked, "{mode:?}");
        assert!(scene.waiting().is_some(), "{mode:?}");
    }
}

#[tokio::test]
async fn an_error_is_told_at_once_while_a_limit_trial_waits_and_it_then_starts() {
    for mode in BOTH_MODES {
        let scene = Scene::new(mode, &[REAL_PPT], vec![propose(&[(REAL_PPT, 900)])]).await;
        let h = scene.spawn();
        pass_time(&h, HOUR).await;
        assert_eq!(scene.env.consults().len(), 1, "{mode:?}");
        scene.bench.push_error(KernelError {
            kind: KernelErrorKind::Mce,
            at_unix_ms: h.clock.now_unix_ms() + 1,
            line: "mce".into(),
            cpu: None,
        });
        wait_for(|| scene.env.consults().len() == 2).await;
        assert_eq!(scene.applies(), 0, "{mode:?}");
        assert!(scene.waiting().is_some(), "{mode:?}");
        assert!(
            scene.env.consults()[1]
                .reasons
                .iter()
                .any(|r| matches!(r, ConsultReason::ErrorEvent | ConsultReason::Monitoring)),
            "{mode:?}"
        );
        // Past the time of the error, which no later look may find again.
        pass_time(&h, HOUR).await;
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

// What a later decision does with the waiting trial. Another knob of the
// phase keeps consultations coming.

/// A scene in normal use over `knobs`, after `answers` have all been given.
pub(crate) async fn answered(knobs: &[&str], answers: Vec<String>) -> (Scene, ExecHarness) {
    let asked = answers.len();
    let scene = Scene::new(TestMode::NormalUse, knobs, answers).await;
    let h = scene.spawn();
    // One more consultation, which is told how the last answer was taken.
    wait_for(|| scene.env.consults().len() > asked).await;
    (scene, h)
}

pub(crate) fn refused_as(context: &ConsultContext, knob: &str, value: i32) -> Option<RejectReason> {
    context.rejections.iter().find_map(|r| match r {
        Rejected::Action {
            knob: k,
            value: v,
            reason,
        }
        | Rejected::MarkDone {
            knob: k,
            value: v,
            reason,
        } if *k == id(knob) && *v == value => Some(reason.clone()),
        _ => None,
    })
}

fn slowing(answer: String, pct: u32) -> String {
    answer.replace(
        r#""explain""#,
        &format!(r#""max_slowdown_pct":{pct},"explain""#),
    )
}

#[tokio::test]
async fn the_same_values_keep_the_waiting_trial_and_take_the_new_slowdown() {
    let knobs = [REAL_PPT, &co(0)];
    let first = slowing(propose(&[(REAL_PPT, 900)]), 10);
    let again = slowing(propose(&[(REAL_PPT, 900)]), 20);
    let (scene, h) = answered(&knobs, vec![first, again]).await;
    h.close().await;
    let trial = scene.waiting().unwrap();
    assert_eq!(trial.changes, [change(REAL_PPT, 900)]);
    assert_eq!(trial.max_slowdown_pct, Some(20));
    assert!(scene.env.consults()[2].rejections.is_empty());
}

#[tokio::test]
async fn another_value_of_a_waiting_knob_replaces_the_waiting_trial() {
    let knobs = [REAL_PPT, REAL_TDC, &co(0)];
    let first = propose(&[(REAL_PPT, 900), (REAL_TDC, 900)]);
    let (scene, h) = answered(&knobs, vec![first, propose(&[(REAL_PPT, 850)])]).await;
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 850)]));
    assert_eq!(
        scene.env.consults()[2].rejections,
        [Rejected::WaitingTrialDropped {
            knobs: vec![id(REAL_TDC)]
        }]
    );
}

#[tokio::test]
async fn the_kept_value_of_a_waiting_knob_takes_the_waiting_trial_back() {
    let knobs = [REAL_PPT, &co(0)];
    let first = propose(&[(REAL_PPT, 900)]);
    let (scene, h) = answered(&knobs, vec![first, propose(&[(REAL_PPT, 1000)])]).await;
    h.close().await;
    assert_eq!(scene.waiting(), None);
    assert!(scene.env.session().trial.is_none());
    assert_eq!(
        scene.env.consults()[2].rejections,
        [Rejected::WaitingTrialDropped {
            knobs: vec![id(REAL_PPT)]
        }]
    );
}

#[tokio::test]
async fn another_limit_trial_is_refused_while_one_waits() {
    let knobs = [REAL_PPT, REAL_TDC];
    let first = propose(&[(REAL_PPT, 900)]);
    let (scene, h) = answered(&knobs, vec![first, propose(&[(REAL_TDC, 900)])]).await;
    let asked = scene.env.consults().len();
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert!(scene.env.session().trial.is_none());
    let told = &scene.env.consults()[asked - 1];
    assert_eq!(
        refused_as(told, REAL_TDC, 900),
        Some(RejectReason::TrialWaits)
    );
    // Told when the time comes, not asked again at once.
    assert_eq!(told.reasons, [ConsultReason::Scheduled]);
}

#[tokio::test]
async fn finishing_a_waiting_knob_at_its_kept_value_is_refused() {
    let knobs = [REAL_PPT, REAL_TDC];
    let finish = decision_json(&[], &[(REAL_PPT, 1000)], "enough");
    let (scene, h) = answered(&knobs, vec![propose(&[(REAL_PPT, 900)]), finish]).await;
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert!(scene.env.session().done_knobs.is_empty());
    assert_eq!(
        refused_as(&scene.env.consults()[2], REAL_PPT, 1000),
        Some(RejectReason::TrialWaits)
    );
}

#[tokio::test]
async fn a_trial_that_is_no_limit_trial_runs_past_the_waiting_one() {
    let co0 = co(0);
    let knobs = [REAL_PPT, co0.as_str()];
    let answers = vec![propose(&[(REAL_PPT, 900)]), propose(&[(&co0, -5)])];
    let scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    keep_real_step(&scene.hwd, &[(&co0, -5)]).await;
    keep_real_step(&scene.hwd, &[(&co0, -10)]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    let h = scene.spawn();
    wait_for(|| scene.passed(&co0, -5)).await;
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
}

// A new plan while a limit trial waits.

pub(crate) fn revision(mode: TestMode, phases: &[&str]) -> String {
    let one = plan_with(Goal::HighestPerformance, mode, &[REAL_PPT], ALL_CORE);
    let mut plan = one.clone();
    plan.phases = phases
        .iter()
        .enumerate()
        .map(|(n, knob)| {
            let mut phase = one.phases[0].clone();
            phase.id = format!("r{n}");
            phase.knobs = vec![id(knob)];
            phase
        })
        .collect();
    let plan = serde_json::to_string(&plan).unwrap();
    decision_json(&[], &[], "revise").replace(
        r#""explain""#,
        &format!(r#""plan_revision":{plan},"explain""#),
    )
}

pub(crate) fn phase_knobs(scene: &Scene) -> Vec<Vec<KnobId>> {
    let plan = scene.env.session().plan.unwrap();
    plan.phases.into_iter().map(|p| p.knobs).collect()
}

#[tokio::test]
async fn a_plan_that_leaves_out_a_waiting_knob_is_refused() {
    let knobs = [REAL_PPT, REAL_TDC];
    let new = revision(TestMode::NormalUse, &[REAL_TDC]);
    let (scene, h) = answered(&knobs, vec![propose(&[(REAL_PPT, 900)]), new]).await;
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert_eq!(phase_knobs(&scene), [vec![id(REAL_PPT), id(REAL_TDC)]]);
    let told = scene.env.consults()[2].rejections.clone();
    let [Rejected::PlanRevision { issues }] = told.as_slice() else {
        panic!("{told:?}");
    };
    assert!(
        issues[0].contains("trial_waits") && issues[0].contains("reordered"),
        "{issues:?}"
    );
    // Told when the time comes, not asked again at once.
    assert_eq!(scene.env.consults()[2].reasons, [ConsultReason::Scheduled]);
}

#[tokio::test]
async fn a_reordered_plan_keeps_the_waiting_trial_which_then_runs() {
    let knobs = [REAL_PPT, REAL_TDC];
    let new = revision(TestMode::NormalUse, &[REAL_TDC, REAL_PPT]);
    let (scene, h) = answered(&knobs, vec![propose(&[(REAL_PPT, 900)]), new]).await;
    assert_eq!(
        phase_knobs(&scene),
        [vec![id(REAL_TDC)], vec![id(REAL_PPT)]]
    );
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

#[tokio::test]
async fn a_plan_without_a_knob_that_is_not_offered_drops_the_waiting_trial() {
    let knobs = [REAL_PPT, REAL_TDC];
    let new = revision(TestMode::NormalUse, &[REAL_TDC]);
    let answers = vec![propose(&[(REAL_PPT, 900)]), new];
    let scene = Scene::new(TestMode::NormalUse, &knobs, answers).await;
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    scene.client.hide_knob(REAL_PPT);
    // A missing knob holds the phase; an error has the model asked anyway.
    scene.bench.push_error(KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms: h.clock.now_unix_ms() + 1,
        line: "mce".into(),
        cpu: None,
    });
    // Simulated time runs on, and with it the consultations of the schedule.
    wait_for(|| scene.env.consults().len() >= 2).await;
    wait_for(|| scene.waiting().is_none()).await;
    h.close().await;
    assert_eq!(phase_knobs(&scene), [vec![id(REAL_TDC)]]);
}

// A running limit trial that is cut by something that says nothing about its
// values waits again.

/// A scene with `PPT 900` waiting for the user to leave.
pub(crate) async fn waiting_ppt(mode: TestMode) -> (Scene, ExecHarness) {
    let scene = Scene::new(mode, &[REAL_PPT], vec![propose(&[(REAL_PPT, 900)])]).await;
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_some()).await;
    (scene, h)
}

/// The first run under load is cut as `fault` says, after `act`.
pub(crate) fn cut_first_load(
    scene: &Scene,
    fault: RunFault,
    mut act: impl FnMut() + Send + 'static,
) {
    let mut fault = Some(fault);
    scene.bench.on_fault(Box::new(move |_, run, _| {
        let fault = fault.take_if(|_| run.load);
        if fault.is_some() {
            act();
        }
        fault
    }));
}

#[tokio::test]
async fn a_user_who_returns_sends_the_trial_back_to_wait() {
    for mode in BOTH_MODES {
        let (scene, h) = waiting_ppt(mode).await;
        let user = scene.user.clone();
        cut_first_load(&scene, RunFault::Cut(Interrupt::UserReturned), move || {
            user.set(Activity::Active)
        });
        scene.away();
        wait_for(|| scene.outcomes(REAL_PPT, 900) == [TrialOutcome::Interrupted]).await;
        pass_time(&h, 8 * HOUR).await;
        assert_eq!(scene.applies(), 1, "{mode:?}");
        assert_eq!(scene.waiting().unwrap().returns.in_a_row, 1, "{mode:?}");
        assert!(!scene.hwd.hwd.lock().await.status().candidate_active);
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        assert_eq!(scene.applies(), 2, "{mode:?}");
    }
}

#[tokio::test]
async fn returns_during_the_programs_own_measurement_neither_end_the_trial_nor_ask() {
    for (lang, needs) in [
        (aituner_ai::Lang::Tr, "en az 2 dakika"),
        (EN, "at least 2 more minutes"),
    ] {
        let decision = propose(&[(REAL_PPT, 900)]);
        let mut scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], vec![decision]).await;
        scene.env.lang = lang;
        let h = scene.spawn();
        wait_for(|| scene.waiting().is_some()).await;
        let asked = scene.env.consults().len();
        let user = scene.user.clone();
        let cut = Arc::new(AtomicBool::new(true));
        let on = cut.clone();
        scene.bench.on_fault(Box::new(move |_, run, _| {
            (run.load && on.load(Ordering::SeqCst)).then(|| {
                user.set(Activity::Active);
                RunFault::Cut(Interrupt::UserReturned)
            })
        }));
        let note = || {
            h.status
                .borrow()
                .limit_trial_wait
                .clone()
                .unwrap_or_default()
        };
        for n in 1..=5 {
            assert_eq!(note().contains(needs), n > 3, "{n}: {}", note());
            scene.away();
            wait_for(|| scene.outcomes(REAL_PPT, 900).len() == n).await;
            pass_time(&h, HOUR).await;
        }
        assert_eq!(scene.waiting().unwrap().changes, [change(REAL_PPT, 900)]);
        assert_eq!(scene.env.consults().len(), asked);
        // What is said is over once the runs are finished.
        cut.store(false, Ordering::SeqCst);
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        assert!(!note().contains(needs), "{}", note());
        h.close().await;
    }
}

#[tokio::test]
async fn a_stop_keeps_the_running_limit_trial_waiting_until_the_next_start() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    // Taken by the hook, or the channel would never close.
    let mut commands = Some(h.commands.clone());
    scene.bench.on_run(Box::new(move |_, run| {
        if let Some(commands) = commands.take_if(|_| run.load) {
            commands.try_send(Command::Stop).unwrap();
        }
    }));
    scene.away();
    wait_for(|| scene.env.session().user_stopped).await;
    wait_for(|| scene.waiting().is_some()).await;
    assert_eq!(scene.applies(), 1);
    assert!(!scene.passed(REAL_PPT, 900));
    h.send(Command::Start {
        goal: Goal::HighestPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

#[tokio::test]
async fn a_restart_of_the_brain_keeps_the_waiting_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    h.close().await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert_eq!(scene.applies(), 0);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

#[tokio::test]
async fn a_brain_that_ends_under_a_limit_trial_starts_it_again() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let brain = h.task.abort_handle();
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            brain.abort();
        }
    }));
    scene.away();
    wait_for(|| h.task.is_finished()).await;
    scene.back();
    assert_eq!(scene.applies(), 1);
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    assert_eq!(scene.applies(), 1, "not applied over the user");
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert!(!scene.passed(REAL_PPT, 900), "nothing passes unmeasured");
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.applies(), 2);
}

fn foreign_error(at_unix_ms: u64) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms,
        line: "mce".into(),
        cpu: None,
    }
}

#[tokio::test]
async fn an_event_of_the_daemon_that_is_not_the_trials_own_sends_it_back() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let client = scene.client.clone();
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            client.inject_event(EventKind::KernelErrorsInPreviousBoot {
                mce: 1,
                nvidia_xid: 0,
                samples: Vec::new(),
            });
        }
    }));
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.applies(), 2);
    assert!(
        scene
            .env
            .consults()
            .iter()
            .any(|c| c.reasons.contains(&ConsultReason::ErrorEvent))
    );
}

#[tokio::test]
async fn an_error_found_before_the_apply_is_told_first() {
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], Vec::new()).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.load_trial = Some(PendingTrial {
        limit_trial: true,
        ..saved_limit_trial()
    });
    // Logged since the last look, which the look before the apply finds.
    session.last_check_ms = START_MS - 100;
    scene.save(&session);
    scene.bench.push_error(foreign_error(START_MS - 10));
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.applies(), 1);
    let first = &scene.env.consults()[0];
    assert_eq!(first.reasons, [ConsultReason::ErrorEvent]);
}

#[tokio::test]
async fn a_thermal_trip_under_the_limit_trial_is_its_own() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    let client = scene.client.clone();
    let mut once = Some(());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load && once.take().is_some() {
            client.inject_event(EventKind::ThermalTrip {
                metric: "cpu.temp_c".parse().unwrap(),
                value_c: 99.0,
                limit_c: 95.0,
                cooling: std::collections::BTreeMap::new(),
            });
        }
    }));
    scene.away();
    wait_for(|| scene.applies() == 1).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.waiting(), None);
    assert_eq!(scene.applies(), 1);
}

/// The model was asked at once over two attempts that could not be carried out
/// and heard of the third when a consultation was due, and that was all.
#[track_caller]
fn assert_asked_about_it(scene: &Scene, mode: TestMode) {
    let asked: Vec<_> = scene
        .env
        .consults()
        .into_iter()
        .map(|c| c.reasons)
        .collect();
    let expected = [
        [ConsultReason::PhaseStart],
        [ConsultReason::ErrorEvent],
        [ConsultReason::ErrorEvent],
        [ConsultReason::Scheduled],
    ];
    assert_eq!(asked, expected, "{mode:?}");
}

#[tokio::test]
async fn a_bench_that_always_fails_is_not_tried_again_and_again() {
    for mode in BOTH_MODES {
        let (scene, h) = waiting_ppt(mode).await;
        scene.bench.on_fault(Box::new(|_, run, _| {
            run.load.then(|| RunFault::Error("no bench".into()))
        }));
        scene.away();
        pass_time(&h, 8 * HOUR).await;
        assert_eq!(scene.applies(), 3, "{mode:?}");
        assert_asked_about_it(&scene, mode);
        assert!(scene.waiting().is_some(), "{mode:?}");
        // The user was there, for longer than one wait of the brain, which may
        // pass in one jump: one more attempt.
        scene.back();
        pass_time(&h, 3 * HOUR).await;
        scene.away();
        pass_time(&h, 8 * HOUR).await;
        assert_eq!(scene.applies(), 4, "{mode:?}");
        assert_asked_about_it(&scene, mode);
        // And one for a request.
        h.send(Command::TestNow).await;
        wait_for(|| scene.applies() == 5).await;
        pass_time(&h, 8 * HOUR).await;
        h.close().await;
        assert_eq!(scene.applies(), 5, "{mode:?}");
        assert!(scene.waiting().is_some(), "{mode:?}");
    }
}

#[tokio::test]
async fn a_daemon_that_takes_the_candidate_back_leaves_the_trial_waiting() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    cut_first_load(&scene, RunFault::Cut(Interrupt::HwdReverted), || ());
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.applies(), 2);
    assert_eq!(
        scene.outcomes(REAL_PPT, 900),
        [TrialOutcome::Interrupted, TrialOutcome::Passed]
    );
}

// A raise while a curve-optimizer value is off factory.

/// A scene with a kept `-10` on core 0 and a kept PPT of 900, and `value`
/// proposed for it.
async fn ppt_next_to_a_tuned_core(value: i32) -> Scene {
    let co0 = co(0);
    let scene = Scene::new(
        TestMode::NormalUse,
        &[REAL_PPT],
        vec![propose(&[(REAL_PPT, value)])],
    )
    .await;
    keep_real_step(&scene.hwd, &[(&co0, -5)]).await;
    keep_real_step(&scene.hwd, &[(&co0, -10)]).await;
    keep_real_step(&scene.hwd, &[(REAL_PPT, 900)]).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    scene.away();
    scene
}

fn retest_runs(scene: &Scene) -> Vec<(PatternKind, Option<u32>)> {
    scene
        .bench
        .runs()
        .iter()
        .filter(|r| r.phase_id == "co_recheck")
        .map(|r| (r.kind, r.cpu))
        .collect()
}

#[tokio::test]
async fn a_raise_tests_the_kept_co_values_on_its_way_and_leaves_no_retest_due() {
    let scene = ppt_next_to_a_tuned_core(950).await;
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 950)).await;
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    assert_eq!(
        retest_runs(&scene),
        [
            (PatternKind::CpuSingleCoreLight, Some(0)),
            (PatternKind::CpuAllCoreHeavy, None)
        ]
    );
    assert!(!scene.env.session().co_recheck);
}

#[tokio::test]
async fn a_wrong_result_in_the_retest_of_a_raise_fails_it() {
    let scene = ppt_next_to_a_tuned_core(950).await;
    scene.bench.on_fault(Box::new(|_, run, _| {
        (run.phase_id == "co_recheck").then(|| RunFault::Mismatch {
            count: 1,
            cpus: vec![0],
        })
    }));
    let h = scene.spawn();
    wait_for(|| !scene.env.trials().is_empty()).await;
    h.close().await;
    assert!(!scene.passed(REAL_PPT, 950));
    assert_eq!(scene.lkg(REAL_PPT).await, 900);
}

#[tokio::test]
async fn a_lowering_leaves_the_retest_of_the_kept_co_values_due() {
    let scene = ppt_next_to_a_tuned_core(850).await;
    scene.bench.never_slower();
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 850)).await;
    // The re-test follows once every phase is done.
    pass_time(&h, 2 * HOUR).await;
    h.close().await;
    let session = scene.env.session();
    assert!(session.co_recheck, "{session:?}");
    assert!(retest_runs(&scene).is_empty());
}

// A monitoring session with a re-test of the kept values due.

/// A kept `-10` on core 0, every phase over `knobs` done and the re-test due,
/// with `edit` applied.
async fn monitoring_scene(knobs: &[&str], edit: impl FnOnce(&mut Session)) -> Scene {
    let co0 = co(0);
    let scene = Scene::new(TestMode::IdleOnly, knobs, Vec::new()).await;
    keep_real_step(&scene.hwd, &[(&co0, -5)]).await;
    keep_real_step(&scene.hwd, &[(&co0, -10)]).await;
    let mut session = scene.session(knobs, ALL_CORE).await;
    session.phase_index = 1;
    session.co_recheck = true;
    edit(&mut session);
    scene.save(&session);
    scene
}

pub(crate) fn waiting_ppt_trial() -> PendingTrial {
    PendingTrial {
        limit_trial: true,
        ..saved_limit_trial()
    }
}

#[tokio::test]
async fn the_retest_waits_behind_a_waiting_limit_trial() {
    let scene = monitoring_scene(&[REAL_PPT], |s| {
        s.load_trial = Some(waiting_ppt_trial());
    })
    .await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    let loaded: Vec<String> = scene
        .bench
        .runs()
        .iter()
        .filter(|r| r.load)
        .map(|r| r.phase_id.clone())
        .collect();
    assert_eq!(loaded.first().map(String::as_str), Some("p1"), "{loaded:?}");
}

#[tokio::test]
async fn the_retest_waits_while_a_limit_trial_waits_for_the_user_to_be_seen() {
    let scene = monitoring_scene(&[REAL_PPT], |s| {
        s.load_trial = Some(waiting_ppt_trial());
    })
    .await;
    scene.bench.on_fault(Box::new(|_, run, _| {
        (run.load && run.phase_id == "p1").then(|| RunFault::Error("no bench".into()))
    }));
    scene.away();
    let h = scene.spawn();
    pass_time(&h, 8 * HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 3);
    assert!(retest_runs(&scene).is_empty());
}

#[tokio::test]
async fn a_limit_trial_that_waits_for_a_knob_does_not_hold_the_retest() {
    let scene = monitoring_scene(&[REAL_PPT], |s| {
        s.load_trial = Some(waiting_ppt_trial());
    })
    .await;
    scene.client.hide_knob(REAL_PPT);
    scene.away();
    let h = scene.spawn();
    wait_for(|| !retest_runs(&scene).is_empty()).await;
    wait_for(|| h.status.borrow().missing_knobs == [id(REAL_PPT)]).await;
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    assert_eq!(scene.applies(), 0);
}

#[tokio::test]
async fn a_co_trial_that_waits_for_a_knob_does_not_hold_the_retest() {
    let co1 = co(1);
    let scene = monitoring_scene(&[&co(0), &co1], |s| {
        s.trial = Some(
            make_trial_session(
                Goal::HighestPerformance,
                TestMode::IdleOnly,
                0,
                &[],
                &[(&co(1), -5)],
                &[(&co(1), 0)],
            )
            .trial
            .unwrap(),
        );
    })
    .await;
    scene.client.hide_knob(&co1);
    scene.away();
    let h = scene.spawn();
    wait_for(|| !retest_runs(&scene).is_empty()).await;
    wait_for(|| h.status.borrow().missing_knobs == [id(&co1)]).await;
    h.close().await;
    let kept = scene.env.session().trial.map(|t| t.changes);
    assert_eq!(kept, Some(vec![change(&co1, -5)]));
    assert_eq!(scene.applies(), 0);
}

#[tokio::test]
async fn a_trial_that_waits_for_a_knob_does_not_hold_the_rest_of_the_phase() {
    let (co0, co1) = (co(0), co(1));
    let knobs = [co0.as_str(), co1.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, vec![propose(&[(&co0, -5)])]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    session.trial = Some(
        make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            0,
            &[],
            &[(&co1, -5)],
            &[(&co1, 0)],
        )
        .trial
        .unwrap(),
    );
    scene.save(&session);
    scene.client.hide_knob(&co1);
    scene.away();
    let h = scene.spawn();
    // The model is asked about the other core, and its trial is tried. (This
    // daemon stand-in refuses the apply while it lists a knob fewer than the
    // daemon has.)
    wait_for(|| scene.applies() > 0).await;
    assert_eq!(scene.env.consults().len(), 1);
    assert_eq!(scene.env.consults()[0].allowed_knobs, [id(&co0)]);
    // Kept, and tried once its knob is back.
    scene.client.show_hidden_knob();
    wait_for(|| scene.passed(&co0, -5) && scene.passed(&co1, -5)).await;
    h.close().await;
}

// Limit trials stopped until the next start.

#[tokio::test]
async fn stopped_limit_trials_drop_the_waiting_one_and_leave_no_dead_end() {
    let finish = decision_json(&[], &[(REAL_PPT, 1000)], "done");
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], vec![finish]).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.limit_trials_stopped = true;
    scene.save(&session);
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.env.session().done_knobs == [id(REAL_PPT)]).await;
    h.close().await;
    assert_eq!(scene.waiting(), None);
    assert_eq!(scene.applies(), 0);
    assert_eq!(scene.outcomes(REAL_PPT, 900), [TrialOutcome::Untested]);
    let told: Vec<_> = scene
        .env
        .consults()
        .iter()
        .filter_map(|c| refused_as(c, REAL_PPT, 900))
        .collect();
    assert_eq!(told, [RejectReason::LimitTrialsStopped]);
}

// The runs of the slot's trial.

/// A two-phase plan: the CPU cores first, under `first`, then PPT under
/// `second`.
fn two_phases(mode: TestMode, first: &str, second: &str) -> aituner_schema::Plan {
    let mut plan = plan_with(Goal::HighestPerformance, mode, &[&co(0)], first);
    let mut limits = plan_with(Goal::HighestPerformance, mode, &[REAL_PPT], second)
        .phases
        .remove(0);
    limits.id = "limits".to_owned();
    plan.phases.push(limits);
    plan
}

fn loaded(scene: &Scene) -> Vec<(String, PatternKind, Duration)> {
    scene
        .bench
        .runs()
        .into_iter()
        .filter(|r| r.load)
        .map(|r| (r.phase_id, r.kind, r.duration))
        .collect()
}

#[tokio::test]
async fn the_slot_uses_the_phase_of_its_limit_knobs_wherever_the_session_stands() {
    let light = r#"{"kind":"cpu_single_core_light","minutes":1}"#;
    for mode in BOTH_MODES {
        for phase_index in [0, 2] {
            let scene = Scene::new(mode, &[REAL_PPT], Vec::new()).await;
            let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
            session.plan = Some(two_phases(mode, light, ALL_CORE));
            session.phase_index = phase_index;
            session.load_trial = Some(waiting_ppt_trial());
            scene.save(&session);
            scene.away();
            let h = scene.spawn();
            wait_for(|| scene.passed(REAL_PPT, 900)).await;
            h.close().await;
            assert_eq!(
                loaded(&scene)[0],
                (
                    "limits".to_owned(),
                    PatternKind::CpuAllCoreHeavy,
                    Duration::from_secs(60)
                ),
                "{mode:?} {phase_index}"
            );
        }
    }
}

// Two trials that could both start.

#[tokio::test]
async fn the_limit_trial_goes_before_another_that_waits_for_the_user_to_leave() {
    let co0 = co(0);
    let knobs = [REAL_PPT, co0.as_str()];
    let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.trial = Some(
        make_trial_session(
            Goal::HighestPerformance,
            TestMode::IdleOnly,
            0,
            &[],
            &[(&co0, -5)],
            &[(&co0, 0)],
        )
        .trial
        .unwrap(),
    );
    scene.save(&session);
    let h = scene.spawn();
    // The brain waits for the user to leave; no simulated time passes.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(scene.applies(), 0);
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900) && scene.passed(&co0, -5)).await;
    h.close().await;
    assert_eq!(
        scene.outcomes(&co0, -5),
        [TrialOutcome::Passed],
        "the other trial is kept and runs after"
    );
    let trials = scene.env.trials();
    let first = trials.first().map(|t| t.knob.clone());
    assert_eq!(first, Some(id(REAL_PPT)), "{trials:?}");
}

// A request to test now, and a computer that cannot tell who is away.

#[tokio::test]
async fn test_now_runs_the_waiting_trial_with_the_user_at_the_computer() {
    for mode in BOTH_MODES {
        let (scene, h) = waiting_ppt(mode).await;
        wait_for(|| h.status.borrow().trial_waits).await;
        h.send(Command::TestNow).await;
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
        // The measurement at factory values, then the trial.
        assert_eq!(scene.applies(), 2, "{mode:?}");
    }
}

#[tokio::test]
async fn without_an_idle_gate_only_test_now_runs_the_waiting_trial() {
    for mode in BOTH_MODES {
        let mut scene = Scene::new(mode, &[REAL_PPT], Vec::new()).await;
        scene.gate = false;
        let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
        session.load_trial = Some(waiting_ppt_trial());
        scene.save(&session);
        scene.away();
        let h = scene.spawn();
        pass_time(&h, 8 * HOUR).await;
        assert_eq!(scene.applies(), 0, "{mode:?}");
        h.send(Command::TestNow).await;
        wait_for(|| scene.passed(REAL_PPT, 900)).await;
        h.close().await;
    }
}

// What the user and the model are told.

#[tokio::test]
async fn the_status_says_what_the_waiting_limit_trial_waits_for() {
    use aituner_ai::Lang;
    for (lang, gate, says, not) in [
        (Lang::En, true, "idle", "cannot tell"),
        (Lang::En, false, "only \"test now\"", "idle"),
        (Lang::Tr, true, "boşta kalmasını", "yalnız"),
        (Lang::Tr, false, "yalnız \"şimdi test et\"", "kalmasını"),
    ] {
        let mut scene = Scene::new(
            TestMode::NormalUse,
            &[REAL_PPT],
            vec![propose(&[(REAL_PPT, 900)])],
        )
        .await;
        scene.env.lang = lang;
        scene.gate = gate;
        let h = scene.spawn();
        let case = format!("{lang:?} gate={gate}");
        wait_for(|| {
            h.status.borrow().limit_trial_wait.is_some()
                && h.status.borrow().waiting == Some(WaitReason::NotIdle)
        })
        .await;
        let status = h.status.borrow().clone();
        let text = status.limit_trial_wait.unwrap();
        assert!(text.contains(says) && !text.contains(not), "{case}: {text}");
        assert!(status.trial_waits, "{case}");
        h.close().await;
    }
}

#[tokio::test]
async fn the_status_drops_the_waiting_note_once_the_trial_has_run() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    wait_for(|| h.status.borrow().limit_trial_wait.is_some()).await;
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    wait_for(|| h.status.borrow().limit_trial_wait.is_none()).await;
    h.close().await;
}

#[tokio::test]
async fn the_model_is_told_the_waiting_trial() {
    let knobs = [REAL_PPT, &co(0)];
    let (scene, h) = answered(&knobs, vec![propose(&[(REAL_PPT, 900)])]).await;
    h.close().await;
    let consults = scene.env.consults();
    assert!(consults[0].waiting_trial.is_empty());
    assert_eq!(consults[1].waiting_trial, [change(REAL_PPT, 900)]);
    assert!(consults[1].history.is_empty(), "it has not failed");
}

// Values of other modules beside a waiting limit trial.

#[tokio::test]
async fn a_fan_proposal_leaves_the_waiting_trial() {
    let knobs = [REAL_PPT, FAN];
    let scene = Scene::with_fan(TestMode::IdleOnly, &knobs, vec![propose(&[(FAN, 170)])]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    session.load_trial = Some(waiting_ppt_trial());
    scene.save(&session);
    let h = scene.spawn();
    wait_for(|| scene.env.session().trial.is_some()).await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900) && scene.passed(FAN, 170)).await;
    h.close().await;
}

#[tokio::test]
async fn a_limit_trial_with_a_fan_value_waits_and_runs_as_a_whole() {
    for mode in BOTH_MODES {
        let knobs = [REAL_PPT, FAN];
        let both = vec![propose(&[(REAL_PPT, 900), (FAN, 170)])];
        let scene = Scene::with_fan(mode, &knobs, both).await;
        let h = scene.spawn();
        wait_for(|| scene.waiting().is_some()).await;
        assert_eq!(
            scene.waiting_changes(),
            Some(vec![change(REAL_PPT, 900), change(FAN, 170)])
        );
        assert_eq!(scene.applies(), 0, "{mode:?}");
        scene.away();
        wait_for(|| scene.passed(REAL_PPT, 900) && scene.passed(FAN, 170)).await;
        h.close().await;
        assert_eq!(scene.applies(), 1, "{mode:?}");
        assert!(!loaded(&scene).is_empty(), "{mode:?}");
    }
}

// What drops the waiting trial.

#[tokio::test]
async fn another_goal_drops_the_waiting_trial() {
    let (scene, h) = waiting_ppt(TestMode::NormalUse).await;
    wait_for(|| h.status.borrow().trial_waits).await;
    h.send(Command::Start {
        goal: Goal::CoolPerformance,
        test_mode: TestMode::NormalUse,
    })
    .await;
    wait_for(|| scene.env.session().goal == Goal::CoolPerformance).await;
    assert_eq!(scene.waiting(), None);
    h.close().await;
}

#[tokio::test]
async fn a_model_that_failed_the_exam_drops_the_waiting_trial() {
    let scene = Scene::new(TestMode::NormalUse, &[REAL_PPT], Vec::new()).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    scene.save(&session);
    scene
        .env
        .store()
        .record_qualification(
            "openrouter",
            "model",
            false,
            true,
            "failed: x",
            START_MS + 1,
        )
        .unwrap();
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.waiting().is_none()).await;
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 0);
}

// An error the model has not heard of.

/// A model that answers its exam and nothing after it, with the trial waiting
/// and `reason` still to be told.
pub(crate) async fn unreachable_model(reason: ConsultReason) -> Scene {
    let env = RealEnv::new(EN, |req: &CompletionRequest| {
        if req.purpose == Purpose::Decision {
            return Err(AiError::Unreachable("down".into()));
        }
        good_model(req)
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    let scene = Scene::on(env, hwd, TestMode::NormalUse, &[REAL_PPT]).await;
    let mut session = scene.session(&[REAL_PPT], ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.pending_reasons = vec![reason];
    scene.save(&session);
    scene.away();
    scene
}

#[tokio::test]
async fn a_model_that_cannot_be_asked_does_not_hold_the_waiting_trial() {
    let scene = unreachable_model(ConsultReason::Scheduled).await;
    let h = scene.spawn();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
}

#[tokio::test]
async fn an_untold_error_holds_the_waiting_trial_while_the_model_cannot_be_asked() {
    let scene = unreachable_model(ConsultReason::ErrorEvent).await;
    let h = scene.spawn();
    pass_time(&h, HOUR).await;
    h.close().await;
    assert_eq!(scene.applies(), 0);
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
}

#[tokio::test]
async fn a_phase_held_by_a_missing_knob_does_not_hold_the_waiting_trial() {
    let co0 = co(0);
    let knobs = [REAL_PPT, co0.as_str()];
    let scene = Scene::new(TestMode::NormalUse, &knobs, Vec::new()).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.load_trial = Some(waiting_ppt_trial());
    session.pending_reasons = vec![ConsultReason::PhaseStart];
    scene.save(&session);
    scene.client.hide_knob(&co0);
    scene.away();
    let h = scene.spawn();
    // The daemon stand-in refuses an apply while it lists a knob fewer than
    // the daemon has, so it is tried again as simulated time runs on.
    wait_for(|| scene.applies() >= 1).await;
    h.close().await;
}

// A look at the log while the trial is pending but not yet applied.

#[tokio::test]
async fn an_error_found_by_a_look_sends_the_pending_trial_back_to_wait() {
    let knobs = [REAL_PPT, &co(0)];
    let scene = Scene::new(TestMode::NormalUse, &knobs, Vec::new()).await;
    // A kept value that is owed a step back.
    keep_real_step(&scene.hwd, &[(&co(0), -5)]).await;
    let mut session = scene.session(&knobs, ALL_CORE).await;
    session.phase_index = 1;
    session.trial = Some(waiting_ppt_trial());
    session.owed_step_backs = vec![OwedStepBack {
        knob: id(&co(0)),
        kept: -5,
        target: Default::default(),
    }];
    scene.save(&session);
    // Another's candidate keeps the step back from being made, and the brain
    // waits in rounds of monitoring.
    scene
        .hwd
        .hwd
        .lock()
        .await
        .apply_candidate(&[change(REAL_PPT, 950)], std::time::Instant::now())
        .unwrap();
    scene.bench.push_error(foreign_error(START_MS + 1));
    // The user is away, so nothing but the look takes the trial back.
    scene.away();
    let h = scene.spawn();
    wait_for(|| scene.env.session().trial.is_none()).await;
    h.close().await;
    assert_eq!(scene.waiting_changes(), Some(vec![change(REAL_PPT, 900)]));
}

// A trial that shares a value that is no limit.

#[tokio::test]
async fn a_value_that_shares_only_a_fan_knob_with_the_waiting_trial_is_refused() {
    for (answer, value) in [
        (propose(&[(FAN, 200)]), 200),
        (decision_json(&[], &[(FAN, 150)], "done"), 150),
    ] {
        // TDC stays open, so the next consultation is made.
        let knobs = [REAL_PPT, REAL_TDC, FAN];
        let first = propose(&[(REAL_PPT, 900), (FAN, 170)]);
        let scene = Scene::with_fan(TestMode::NormalUse, &knobs, vec![first, answer]).await;
        let h = scene.spawn();
        wait_for(|| scene.env.consults().len() > 2).await;
        h.close().await;
        assert_eq!(
            scene.waiting_changes(),
            Some(vec![change(REAL_PPT, 900), change(FAN, 170)])
        );
        assert!(scene.env.session().trial.is_none(), "{value}");
        assert!(scene.env.session().done_knobs.is_empty(), "{value}");
        let told = &scene.env.consults()[2];
        assert_eq!(
            refused_as(told, FAN, value),
            Some(RejectReason::TrialWaits),
            "{:?}",
            told.rejections
        );
        assert_eq!(told.reasons, [ConsultReason::Scheduled], "{value}");
    }
}

/// That it is to be finished there says the model, and it is not asked again
/// over it once the values have passed.
#[tokio::test]
async fn a_limit_finished_at_the_value_that_waits_is_finished_once_it_passed() {
    let finish = decision_json(&[], &[(REAL_PPT, 900)], "enough");
    let answers = vec![propose(&[(REAL_PPT, 900)]), finish];
    // The other knob keeps the consultations of the schedule going.
    let (scene, h) = answered(&[REAL_PPT, &co(0)], answers).await;
    assert_eq!(scene.waiting().unwrap().done_after, [id(REAL_PPT)]);
    scene.away();
    wait_for(|| scene.passed(REAL_PPT, 900)).await;
    h.close().await;
    assert_eq!(scene.env.session().done_knobs, [id(REAL_PPT)]);
}
