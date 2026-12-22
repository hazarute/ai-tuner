//! A limit trial waits in its own slot and runs under the program's loads
//! while the user is away, or when the user asks for the test.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::{
    AiError, CompletionRequest, ConsultContext, ConsultReason, Purpose, RejectReason, Rejected,
    TrialOutcome,
};
use aituner_brain::{
    Clock, Executor, ExecutorParts, IdleGate, PaceSetting, PendingTrial, Session, SocketHwdClient,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{Goal, KnobChange, KnobId, TestMode};
use tokio::sync::watch;

use crate::executor::{START_MS, cores, good_model};
use crate::limit_blame::*;
use crate::support::{
    CountingHwd, ExecHarness, FakeActivity, FakeAwake, REAL_PPT, REAL_TDC, RealBench, RealHwd,
};

pub(crate) const EN: aituner_ai::Lang = aituner_ai::Lang::En;
pub(crate) const ALL_CORE: &str = r#"{"kind":"cpu_all_core_heavy","minutes":1}"#;
const IDLE: Activity = Activity::Idle { since_unix_ms: 1 };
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
    /// Whether the brain can tell when the user is away.
    pub(crate) gate: bool,
    pub(crate) mode: TestMode,
}

impl Scene {
    /// Real hardware, a user at the computer and a phase over `knobs` that is
    /// about to be asked about.
    pub(crate) async fn new(mode: TestMode, knobs: &[&str], answers: Vec<String>) -> Self {
        let env = RealEnv::new(EN, scripted(answers));
        let hwd = setup_real_hwd(env.dir.path(), Goal::PushLimits).await;
        let client = Arc::new(CountingHwd::new(Arc::new(SocketHwdClient::new(
            &hwd.socket,
        ))));
        let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
        let scene = Self {
            env,
            hwd,
            client,
            bench,
            user: Arc::new(FakeActivity::new(Activity::Active)),
            gate: true,
            mode,
        };
        let mut session = scene.session(knobs, ALL_CORE).await;
        session.pending_reasons = vec![ConsultReason::PhaseStart];
        scene.save(&session);
        scene
    }

    /// A session with a plan over `knobs` that runs `pattern`, caught up with
    /// the daemon's events.
    pub(crate) async fn session(&self, knobs: &[&str], pattern: &str) -> Session {
        let mut s = Session::new(Goal::PushLimits, self.mode);
        s.plan = Some(plan_with(Goal::PushLimits, self.mode, knobs, pattern));
        s.last_event_seq = Some(self.hwd.hwd.lock().await.status().last_event_seq);
        s.last_check_ms = START_MS;
        s.last_look_ms = START_MS;
        s.last_consult_ms = START_MS;
        s
    }

    pub(crate) fn save(&self, session: &Session) {
        self.env.store().save_session(session).unwrap();
    }

    pub(crate) fn spawn(&self) -> ExecHarness {
        let (tx, _) = watch::channel(empty_status());
        let gate = self
            .gate
            .then(|| IdleGate::new(self.user.clone(), Arc::new(FakeAwake::default())));
        let exec = Executor::new(ExecutorParts {
            hwd: self.client.clone(),
            providers: provider_source(self.env.provider.clone()),
            bench: Box::new(self.bench.clone()),
            store: self.env.store(),
            clock: self.env.clock.clone(),
            gate,
            cfg: cfg_for(self.env.lang),
            status: tx,
            cores: cores(),
            pace: Arc::new(PaceSetting::open(self.env.dir.path())),
            cpu_use: None,
        });
        crate::support::spawn_executor(exec, self.env.clock.clone())
    }

    pub(crate) fn away(&self) {
        self.user.set(IDLE);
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
pub(crate) async fn pass_time(h: &ExecHarness, d: Duration) {
    let end = h.clock.now_unix_ms() + u64::try_from(d.as_millis()).unwrap();
    wait_for(|| h.clock.now_unix_ms() >= end).await;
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
            [aituner_schema::PatternKind::CpuAllCoreHeavy],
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

fn saved_limit_trial() -> PendingTrial {
    make_trial_session(
        Goal::PushLimits,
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
async fn answered(knobs: &[&str], answers: Vec<String>) -> (Scene, ExecHarness) {
    let asked = answers.len();
    let scene = Scene::new(TestMode::NormalUse, knobs, answers).await;
    let h = scene.spawn();
    // One more consultation, which is told how the last answer was taken.
    wait_for(|| scene.env.consults().len() > asked).await;
    (scene, h)
}

fn refused_as(context: &ConsultContext, knob: &str, value: i32) -> Option<RejectReason> {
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

fn revision(mode: TestMode, phases: &[&str]) -> String {
    let one = plan_with(Goal::PushLimits, mode, &[REAL_PPT], ALL_CORE);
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

fn phase_knobs(scene: &Scene) -> Vec<Vec<KnobId>> {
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
    wait_for(|| scene.env.consults().len() == 2).await;
    wait_for(|| scene.waiting().is_none()).await;
    h.close().await;
    assert_eq!(phase_knobs(&scene), [vec![id(REAL_TDC)]]);
}
