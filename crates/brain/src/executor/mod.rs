//! The state machine that drives tuning.
//!
//! Each round of [`Executor::run`] carries out the commands that arrived,
//! brings the session in line with the daemon and takes one step of work.
//! Every wait also listens for commands.

mod commands;
mod consult;
mod deaths;
mod gain;
mod inbox;
mod model;
mod monitor;
mod plan;
mod progress;
mod proof;
mod recheck;
mod reconcile;
mod schedule;
mod slot;
mod slot_ends;
mod speed;
mod stopped;
mod trial;
mod trial_use;
mod untried;
mod usage;
mod verdict;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{
    BoxFuture, ConsultReason, FinishedLoad, Lang, Measured, Provider, RejectReason, TrialOutcome,
    TrialRecord, WindowSummary, is_boost_knob, raises_boost,
};
use aituner_platform::{CpuUsage, KernelError, PhysicalCore};
use aituner_schema::limits::moved_away;
use aituner_schema::{
    BrainStatus, Goal, KnobChange, KnobId, KnobState, Language, Stage, TestMode, WaitReason,
};
use tokio::sync::{mpsc, watch};

use crate::bench::{BenchRun, TestBench};
use crate::clock::Clock;
use crate::config::{BrainConfig, LangSelect};
use crate::hwd_client::HwdClient;
use crate::idle_gate::IdleGate;
use crate::pace::PaceSetting;
use crate::provider_registry::account;
use crate::store::{
    HistoryStore, MonthCost, OwedStepBack, PendingTrial, ReferenceRun, Session, SpeedReference,
    SpeedStop, StepBackTarget,
};
use deaths::Bench;
use inbox::Inbox;
use model::{Blocked, Hold};
use reconcile::Reconciled;
pub use trial::{expand, watch_revert};
use usage::UseMeter;

/// The settings the executor works with.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecConfig {
    /// Language of the texts the model writes for the user.
    pub lang: Lang,
    /// The provider the model is asked at, by the name its key is stored
    /// under. Together with `model` it is what an exam verdict is kept for.
    pub provider: String,
    /// The model asked, as the provider is told it.
    pub model: String,
    pub monthly_budget_usd: Option<f64>,
    pub max_calls_per_day: u32,
    pub max_invalid_answers: u32,
    /// Length of each run of the baseline measurement.
    pub baseline: Duration,
    /// Wait after the daemon or the test bench could not be used.
    pub hwd_retry: Duration,
    pub sleeping_retry: Duration,
    pub no_key_retry: Duration,
    pub budget_recheck: Duration,
    pub no_connection_retry: Duration,
    pub invalid_answer_retry: Duration,
    pub monitor_interval: Duration,
    /// Length of each run of the test that follows a change of a ceiling.
    pub co_recheck: Duration,
}

impl ExecConfig {
    /// The language of the texts for the user, as the status names it.
    pub fn language(&self) -> Language {
        match self.lang {
            Lang::Tr => Language::Tr,
            Lang::En => Language::En,
        }
    }
}

impl From<&BrainConfig> for ExecConfig {
    fn from(config: &BrainConfig) -> Self {
        let seconds = Duration::from_secs;
        let minutes = |m: u64| Duration::from_secs(m.saturating_mul(60));
        Self {
            lang: match config.language {
                LangSelect::Tr => Lang::Tr,
                LangSelect::En => Lang::En,
            },
            provider: account(config.provider).to_owned(),
            model: config.model.trim().to_owned(),
            monthly_budget_usd: config.monthly_budget_usd,
            max_calls_per_day: config.max_calls_per_day,
            max_invalid_answers: config.max_invalid_answers,
            baseline: minutes(config.baseline_minutes.into()),
            hwd_retry: seconds(config.hwd_retry_s),
            sleeping_retry: seconds(config.sleeping_retry_s),
            no_key_retry: seconds(config.no_key_retry_s),
            budget_recheck: minutes(config.budget_recheck_min),
            no_connection_retry: minutes(config.no_connection_retry_min),
            invalid_answer_retry: minutes(config.invalid_answer_retry_min),
            monitor_interval: minutes(config.monitor_interval_min),
            co_recheck: minutes(config.co_recheck_minutes.into()),
        }
    }
}

/// What the user asks of the executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Start {
        goal: Goal,
        test_mode: TestMode,
    },
    Stop,
    /// Test the trial that waits for use at once, with loads.
    TestNow,
}

/// Why [`Executor::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecOutcome {
    /// The command channel was closed.
    Stopped,
    /// The computer is going down under a test; nothing more may be written.
    MachineCrashed,
}

/// Whether a model can be asked right now.
pub enum ProviderLookup {
    Ready(Arc<dyn Provider>),
    NoKey,
    /// The keyring is locked or cannot be reached.
    KeyringUnavailable,
    NoModel,
}

/// Looks up the provider with the key and model currently set.
pub type ProviderSource = Arc<dyn Fn() -> BoxFuture<'static, ProviderLookup> + Send + Sync>;

/// What an [`Executor`] is built from.
pub struct ExecutorParts {
    pub hwd: Arc<dyn HwdClient>,
    pub providers: ProviderSource,
    pub bench: Box<dyn TestBench>,
    pub store: HistoryStore,
    pub clock: Arc<dyn Clock>,
    /// `None` where it cannot be told whether the user is away.
    pub gate: Option<IdleGate>,
    pub cfg: ExecConfig,
    /// Where the executor publishes what it is doing.
    pub status: watch::Sender<BrainStatus>,
    /// The physical CPU cores of this computer.
    pub cores: Vec<PhysicalCore>,
    /// How the wait for the next consultation grows while consulting leads
    /// to nothing: the user's setting, which may change while this runs.
    pub pace: Arc<PaceSetting>,
    /// How much the computer is used. `None` where that cannot be told: use
    /// is then not made a condition of anything.
    pub cpu_use: Option<Arc<dyn CpuUsage>>,
}

/// A test took the computer down.
struct MachineCrashed;

/// Drives tuning: one instance for the life of the service.
pub struct Executor {
    hwd: Arc<dyn HwdClient>,
    providers: ProviderSource,
    bench: Bench,
    store: HistoryStore,
    clock: Arc<dyn Clock>,
    gate: Option<Arc<IdleGate>>,
    cfg: ExecConfig,
    status: watch::Sender<BrainStatus>,
    cores: Vec<PhysicalCore>,
    pace: Arc<PaceSetting>,
    use_meter: Arc<UseMeter>,
    /// Whether the daemon drives real hardware, as of the last look at it.
    /// Taken as real until it has said otherwise.
    real_hardware: bool,
    /// `None` until the user starts for the first time.
    session: Option<Session>,
    /// Kept until the next start or until the provider refuses us.
    provider: Option<Arc<dyn Provider>>,
    inbox: Inbox,
    /// Trial history is committed together with the session that judged it.
    trial_records: Vec<TrialRecord>,
    /// The candidate identity in the last committed session.
    durable_candidate_id: Option<String>,
    /// The wait a failed call to the model asked for, and when it began.
    /// While monitoring the loop goes on and must not ask again before.
    model_wait: Option<(Blocked, u64)>,
    /// Trials in a row that could not be carried out.
    broken_trials: u32,
    /// A trial's candidate is on the hardware waiting for the computer to be
    /// used.
    extending: bool,
    /// An idle test ended without a verdict while the gate still said idle;
    /// no new idle test starts until a step sees the gate not idle.
    idle_rearm: bool,
    /// Curve Optimizer cores whose idle-test loads all finished without error
    /// in the current attempt.
    idle_proven: Vec<u32>,
    /// The loads that the attempt under way puts each tuned core through, by
    /// the number of the core. All of them are finished once it is kept.
    core_loads: BTreeMap<u32, Vec<FinishedLoad>>,
    /// The values last tested under the program's loads, or about to be, with
    /// every run that takes.
    trial_runs: (Vec<KnobChange>, Vec<BenchRun>),
    /// The user asked to test the trial that waits for use now: its loads
    /// run, whatever the use of the computer. Held while that trial is not
    /// over.
    test_now: bool,
    /// The request to keep the computer awake for the test was given up for
    /// lack of an answer.
    lock_given_up: bool,
    /// Sweeps in a row of the test of the kept curve-optimizer values that
    /// were cut by a failure of the bench or the daemon, with no run finished
    /// between them.
    cut_sweeps: u32,
    /// What the model said about its last decision.
    last_explain: Option<String>,
    /// The same while `last_explain` says why limit trials are stopped.
    model_explain: Option<String>,
    /// A passed exam whose verdict could not be written yet.
    unsaved_pass: Option<(String, Option<i64>)>,
    /// Knobs of the current phase that are not currently offered by `hwd`.
    missing_knobs: Vec<KnobId>,
    /// Knobs of the deferred trial that are not offered; it is not ready for
    /// as long as there is one.
    deferred_missing: Vec<KnobId>,
    /// What is kept was seen since the brain started, and since a value of a
    /// core was kept.
    seen_noted: bool,
    /// A candidate was on the hardware when this step began.
    candidate_seen: bool,
    /// The gain of the kept core values is being measured.
    gain_running: bool,
    /// No core that is offered is left for the re-test of the kept values, as
    /// the list was last read for a trial that waits.
    nothing_to_retest: bool,
    /// What the daemon had logged was taken up since the brain started.
    log_heard: bool,
    /// The step backs that wait for knobs not offered when the list was last
    /// read, and how long to wait before the list is read for them again.
    absent_step_backs: Option<(Vec<OwedStepBack>, Duration)>,
    /// Knobs of the limit trial in the slot that are not offered.
    slot_missing: Vec<KnobId>,
    /// Knobs of the pending trial that are not offered: it is kept, and the
    /// other work goes on meanwhile.
    trial_missing: Vec<KnobId>,
    /// Attempts of the limit trial could not be carried out again and again:
    /// none is made until the user has been seen or asks for the test.
    slot_held: bool,
    /// The user was seen to be away, and not to be back since.
    seen_away: bool,
    /// An attempt of the limit trial was broken off: the next one does not
    /// begin before this time.
    slot_not_before: Option<u64>,
    /// The reference that was just measured, for the attempt that follows it.
    go_reference: Option<SpeedReference>,
    /// The measurement of the reference that was closed last, for whoever
    /// made it.
    closed_reference: Option<ReferenceRun>,
    /// The events heard since the last reconciliation that the daemon took for
    /// a crash of the computer, which it was not.
    no_crash: Vec<u64>,
    /// The finished run on every core of the reference that is measured now.
    half_read: Option<f64>,
    /// A run was finished and stored since the user last left.
    run_kept: bool,
    /// When the last attempt of a trial, or the measurement of the reference
    /// that it began with, was begun, on the clock that stands still while the
    /// computer sleeps.
    undisturbed_from: u64,
}

impl Executor {
    /// An executor that carries on with the session saved in `store`.
    pub fn new(parts: ExecutorParts) -> Executor {
        let ExecutorParts {
            hwd,
            providers,
            bench,
            store,
            clock,
            gate,
            cfg,
            status,
            cores,
            pace,
            cpu_use,
        } = parts;
        // An unreadable session leaves tuning stopped until the next start.
        let mut session = store.load_session().unwrap_or_else(|e| {
            eprintln!("brain: cannot read the saved session: {e}");
            None
        });
        // A running mark from the same boot means the brain ended without a
        // machine crash, so it must not blame a later unrelated crash.
        if let Some(s) = &mut session
            && s.co_recheck_running
            && let (Some(then), Some(now)) =
                (s.co_recheck_boot.as_deref(), bench.boot_id().as_deref())
            && then == now
        {
            s.clear_recheck_mark();
        }
        let durable_candidate_id = session
            .as_ref()
            .and_then(Session::owned_candidate_id)
            .map(str::to_owned);
        let last_explain = session
            .as_ref()
            .filter(|s| s.limit_trials_stopped)
            .map(|s| limit_stop_message(cfg.lang, s.speed.stop, s.raised_boost()));
        let slot_held = session.as_ref().is_some_and(|s| s.slot_held);
        let mut executor = Executor {
            hwd,
            providers,
            bench: Bench::new(bench),
            store,
            clock,
            gate: gate.map(Arc::new),
            cfg,
            status,
            use_meter: Arc::new(UseMeter::new(cpu_use).with_cores(&cores)),
            cores,
            pace,
            real_hardware: true,
            trial_records: Vec::new(),
            durable_candidate_id,
            session,
            provider: None,
            inbox: Inbox::default(),
            model_wait: None,
            broken_trials: 0,
            extending: false,
            idle_rearm: false,
            idle_proven: Vec::new(),
            core_loads: BTreeMap::new(),
            trial_runs: Default::default(),
            test_now: false,
            lock_given_up: false,
            cut_sweeps: 0,
            last_explain,
            model_explain: None,
            unsaved_pass: None,
            missing_knobs: Vec::new(),
            deferred_missing: Vec::new(),
            seen_noted: false,
            candidate_seen: false,
            gain_running: false,
            log_heard: false,
            nothing_to_retest: false,
            absent_step_backs: None,
            slot_missing: Vec::new(),
            trial_missing: Vec::new(),
            slot_held,
            seen_away: false,
            slot_not_before: None,
            go_reference: None,
            closed_reference: None,
            no_crash: Vec::new(),
            half_read: None,
            run_kept: false,
            undisturbed_from: 0,
        };
        let (stage, waiting) = match &executor.session {
            Some(s) if !s.user_stopped => (s.stage, s.waiting),
            _ => (Stage::Stopped, None),
        };
        executor.publish(stage, waiting);
        executor
    }

    /// The pace setting this executor follows.
    pub fn pace(&self) -> Arc<PaceSetting> {
        self.pace.clone()
    }

    /// The status the executor publishes.
    pub fn subscribe(&self) -> watch::Receiver<BrainStatus> {
        self.status.subscribe()
    }

    /// Works until the command channel closes or the computer crashes.
    ///
    /// Closing the channel takes a candidate back but does not stop tuning:
    /// the next run carries on.
    pub async fn run(&mut self, commands: mpsc::Receiver<Command>) -> ExecOutcome {
        self.inbox = Inbox::new(commands);
        loop {
            while let Some(command) = self.inbox.next() {
                self.handle(command).await;
            }
            if self.inbox.take_test_now() {
                self.note_test_now();
            }
            if self.inbox.is_closed() {
                self.revert_trial_candidate().await;
                if let Some(session) = &mut self.session {
                    session.running_in = None;
                }
                self.save();
                return ExecOutcome::Stopped;
            }
            if self.session.as_ref().is_none_or(|s| s.user_stopped) {
                self.stay_stopped().await;
                continue;
            }
            if let Err(MachineCrashed) = self.step().await {
                return ExecOutcome::MachineCrashed;
            }
            self.save();
        }
    }

    /// One step of the work of a running session.
    async fn step(&mut self) -> Result<(), MachineCrashed> {
        let candidate_active = match self.reconcile().await {
            Reconciled::Ready { candidate_active } => candidate_active,
            Reconciled::Stopped => return Ok(()),
            Reconciled::Blocked(blocked) => {
                self.wait(blocked).await;
                return Ok(());
            }
        };
        self.candidate_seen = candidate_active;
        let read = self.note_waiting_knobs().await;
        if self.real_hardware {
            if let Some(knobs) = &read {
                self.adopt_limit_trials(knobs);
            }
            self.drop_unwanted_limit_trial();
            // What a boot is seen with, once and after each kept value: it
            // tells what a crash of it can be blamed on.
            match &read {
                Some(knobs) => self.note_seen(knobs),
                None if self.seen_noted => {}
                None => {
                    if let Ok(knobs) = self.hwd.knobs().await {
                        self.note_seen(&knobs);
                    }
                }
            }
        }
        self.note_parked_trial(read.as_deref());
        self.settle_set_aside(read.as_deref());
        // Before the model is asked: its answer may change the trial.
        self.note_retest_turn();
        let asks = self.trial_asks();
        let Some(session) = &self.session else {
            return Ok(());
        };
        let planless = session.plan.is_none();
        let trial = session.trial.is_some() && !asks && !self.trial_stands_aside();
        let reasons = !session.pending_reasons.is_empty();
        let monitoring = session.is_monitoring();
        // A request to test now is spent with the trial it was for.
        if !trial && session.deferred_trial.is_none() && session.load_trial.is_none() {
            self.test_now = false;
            self.lock_given_up = false;
        }
        if !trial {
            self.idle_proven.clear();
        }
        self.note_presence();
        if self.is_idle_test()
            && self
                .session
                .as_ref()
                .and_then(|s| s.trial.as_ref())
                .is_some_and(|t| t.applied_ms.is_none() && t.candidate_id.is_none())
            && !self.gate.as_ref().is_some_and(|g| g.is_idle())
        {
            self.back_to_deferred();
            return Ok(());
        }
        if self.inbox.is_pending() {
            return Ok(());
        }
        // A kept value that raised a machine check goes back before anything
        // else is done.
        self.owe_raised_boost().await;
        if let Err(blocked) = self.settle_step_backs().await {
            self.hold_back(blocked).await;
            return Ok(());
        }
        if self.inbox.is_pending() {
            return Ok(());
        }
        // A limit trial that may start now goes before any other work.
        if !planless && self.start_limit_trial(false).await {
            return Ok(());
        }
        if !planless && trial {
            // What a model that failed its exam decided is not carried out.
            match self.has_failed_exam() {
                Ok(false) => {}
                Ok(true) => {
                    self.drop_trial_of_failed_model().await;
                    return Ok(());
                }
                Err(blocked) => {
                    self.hold_back(blocked).await;
                    return Ok(());
                }
            }
            return self.run_trial(candidate_active).await;
        }
        // A trial that was put off is tried again, with nobody asked, once the
        // computer has been used; anything the model is to be told comes first.
        if self.deferred_will_restart() {
            return self.restart_deferred().await;
        }
        if planless || monitoring {
            self.missing_knobs.clear();
        } else if !trial {
            if self.real_hardware {
                // One read for the step: a knob that returns between two
                // would be missing for the trial that was put off and there
                // for a consultation, which would overtake it.
                let offered = match read {
                    Some(knobs) => knobs,
                    None => match self.hwd.knobs().await {
                        Ok(knobs) => knobs,
                        Err(e) => {
                            self.wait(self.hwd_blocked(&e)).await;
                            return Ok(());
                        }
                    },
                };
                let (missing, urgent) = match self.session.as_ref() {
                    Some(session) => (
                        missing_phase_knobs(session, &offered),
                        has_urgent_reason(&session.pending_reasons),
                    ),
                    None => (Vec::new(), false),
                };
                let held = self.missing_holds_phase(&missing, &offered);
                self.missing_knobs = missing;
                if held && !urgent {
                    // No question is asked meanwhile, which stops no work
                    // that needs none.
                    let blocked = Blocked::after(WaitReason::KnobNotOffered, self.cfg.hwd_retry);
                    let goes_on = self.model_still_blocked().is_some()
                        || self.goes_on_unasked(blocked, asks, candidate_active);
                    // The next step, in which the trial no longer asks, tells
                    // whether it or the re-test goes on.
                    if goes_on && asks {
                        return Ok(());
                    }
                    if goes_on && self.recheck_wanted(candidate_active, true) {
                        return self.recheck_or_monitor(candidate_active).await;
                    }
                    self.hold_for_model(blocked).await;
                    return Ok(());
                }
            } else {
                self.missing_knobs.clear();
            }
        }
        if planless || reasons {
            if !planless && let Some(blocked) = self.model_still_blocked() {
                // A limit trial that may start needs no model, nor does a test
                // the user asked for.
                if self.start_limit_trial(true).await {
                    return Ok(());
                }
                if self.test_now_goes_on() {
                    return self.restart_deferred().await;
                }
                // Nor does the test of the kept values. It comes last, as it
                // may be due and not be able to run.
                if self.recheck_wanted(candidate_active, true) {
                    return self.recheck_or_monitor(candidate_active).await;
                }
                self.hold_for_model(blocked).await;
                return Ok(());
            }
            let provider = match self.gates().await {
                Ok(Some(provider)) => provider,
                Ok(None) => return Ok(()),
                Err(blocked) => {
                    if self.start_limit_trial(true).await {
                        return Ok(());
                    }
                    if self.test_now_goes_on() {
                        return self.restart_deferred().await;
                    }
                    if planless || !self.goes_on_unasked(blocked, asks, candidate_active) {
                        self.hold_for_model(blocked).await;
                    }
                    return Ok(());
                }
            };
            if planless {
                return self.make_plan(provider).await;
            }
            self.consult(provider, asks, candidate_active).await;
        } else if monitoring || self.recheck_wanted(candidate_active, false) {
            return self.recheck_or_monitor(candidate_active).await;
        } else if self.look_due() {
            let due = self.consult_wanted();
            self.check_for_errors(due).await;
        } else {
            return self.wait_until_consult().await;
        }
        Ok(())
    }

    /// Whether work that needs no model goes on though a question is due that
    /// cannot be asked, because of `blocked`: the trial that was to be asked
    /// beside (`asks`), or the due test of the kept values. The question then
    /// waits for the end of the block without holding that work up: the next
    /// step sees to it.
    fn goes_on_unasked(&mut self, blocked: Blocked, asks: bool, candidate_active: bool) -> bool {
        let trial = asks && !self.trial_is_parked();
        let retest = self.real_hardware && self.recheck_wanted(candidate_active, true);
        if trial || retest {
            self.model_wait = Some((blocked, self.clock.now_unix_ms()));
        }
        trial || retest
    }

    /// Refreshes `self.missing_knobs` from the latest `offered` knobs on real
    /// hardware and clears it on the simulator.
    pub(super) fn refresh_missing_knobs(&mut self, offered: &[KnobState]) {
        if self.real_hardware {
            self.missing_knobs = self
                .session
                .as_ref()
                .map_or_else(Vec::new, |session| missing_phase_knobs(session, offered));
        } else {
            self.missing_knobs.clear();
        }
    }

    /// The knobs of `changes` that are not offered on real hardware. A trial
    /// with such a knob is kept until it is back.
    fn missing_of(&self, changes: &[KnobChange], offered: &[KnobState]) -> Vec<KnobId> {
        changes
            .iter()
            .filter(|c| self.real_hardware && !offered.iter().any(|k| k.spec.id == c.knob))
            .map(|c| c.knob.clone())
            .collect()
    }

    /// Whether a knob of `changes` is missing, in which case the status is to
    /// name it.
    fn misses_knob(&mut self, changes: &[KnobChange], offered: &[KnobState]) -> bool {
        let missing = self.missing_of(changes, offered);
        let misses = !missing.is_empty();
        if misses {
            self.missing_knobs = missing;
        }
        misses
    }

    /// Whether the pending trial cannot go on yet, so that other work does: it
    /// waits for a knob, or for the end of a pause.
    pub(super) fn trial_is_parked(&self) -> bool {
        !self.trial_missing.is_empty() || self.trial_pauses()
    }

    /// Whether other work goes before the pending trial: it cannot go on yet,
    /// or it fits no pause of the user and the kept values are to be tested.
    pub(super) fn trial_stands_aside(&self) -> bool {
        self.trial_is_parked() || self.lets_retest_first() && self.retest_goes_first()
    }

    /// Whether the due re-test of the kept values goes before the pending
    /// trial: that fits no pause of the user, or the re-test was given its turn
    /// by one that did not. It keeps the turn whatever became of that trial:
    /// a model that changes something at each question would put the re-test
    /// off for ever otherwise.
    pub(super) fn lets_retest_first(&self) -> bool {
        let kept_turn = self.session.as_ref().is_some_and(|s| {
            let trial = s.trial.as_ref();
            s.retest_first
                && trial.is_none_or(|t| !t.limit_trial && self.keeps_progress(t))
                && self.gate.is_some()
                && !self.test_now
        });
        kept_turn || self.stuck_trial().is_some()
    }

    /// The re-test keeps the turn that a trial gave it until it is made.
    fn note_retest_turn(&mut self) {
        if self.stuck_trial().is_some()
            && self.retest_goes_first()
            && let Some(session) = &mut self.session
        {
            session.retest_first = true;
        }
    }

    /// The pending trial, other than a limit trial, that fits no pause of the
    /// user.
    pub(super) fn stuck_trial(&self) -> Option<&PendingTrial> {
        let trial = self.session.as_ref()?.trial.as_ref()?;
        (!trial.limit_trial && self.fits_no_pause(trial)).then_some(trial)
    }

    /// Whether the last pauses of the user were all too short for the next run
    /// of `trial`: the one rule for the slot and the pending trial. A test that
    /// the user asked for waits for no pause.
    pub(super) fn fits_no_pause(&self, trial: &PendingTrial) -> bool {
        trial.returns.fits_none()
            && self.gate.is_some()
            && !self.test_now
            && self.keeps_progress(trial)
    }

    /// Notes which knobs the trials that wait are missing, and returns the
    /// knobs read for that. `None` where no trial needs them or they cannot
    /// be read, which leaves what was known.
    async fn note_waiting_knobs(&mut self) -> Option<Vec<KnobState>> {
        let changes_of = |trial: Option<&PendingTrial>| trial.map(|t| t.changes.clone());
        let session = self.session.as_ref().filter(|_| self.real_hardware);
        let pending = session.and_then(|s| s.trial.as_ref());
        let set_aside = session.is_some_and(|s| !s.held_trials.is_empty());
        let deferred = session
            .filter(|_| self.deferred_waits())
            .and_then(|s| s.deferred_trial.as_ref());
        let deferred = changes_of(deferred);
        let slot = changes_of(session.and_then(|s| s.load_trial.as_ref()));
        // A trial of a session that has no slot yet is looked at once.
        let unsorted = session.is_some_and(|s| {
            s.load_trial.is_none()
                && s.deferred_trial
                    .iter()
                    .chain(pending)
                    .any(|t| !t.limit_trial)
        });
        if deferred.is_none() {
            self.deferred_missing.clear();
        }
        if slot.is_none() {
            self.slot_missing.clear();
        }
        if deferred.is_none() && slot.is_none() && !set_aside && !unsorted && pending.is_none() {
            return None;
        }
        let knobs = self.hwd.knobs().await.ok()?;
        self.nothing_to_retest = self.cores_due(&knobs).is_empty();
        if let Some(changes) = deferred {
            self.deferred_missing = self.missing_of(&changes, &knobs);
        }
        if let Some(changes) = slot {
            self.slot_missing = self.missing_of(&changes, &knobs);
        }
        Some(knobs)
    }

    async fn wait(&mut self, blocked: Blocked) {
        self.publish(Stage::Waiting, Some(blocked.reason));
        match blocked.hold {
            Hold::For(delay) => self.sleep(delay).await,
            Hold::UntilCommand => self.inbox.wait().await,
        }
    }

    fn save(&mut self) -> bool {
        if let Some(session) = &self.session
            && let Err(e) = self.store.save_progress(session, &self.trial_records)
        {
            eprintln!("brain: cannot save the session: {e}");
            return false;
        }
        self.durable_candidate_id = self
            .session
            .as_ref()
            .and_then(Session::owned_candidate_id)
            .map(str::to_owned);
        self.trial_records.clear();
        true
    }

    /// Saves the session in its new stage and tells whoever watches.
    fn publish(&mut self, stage: Stage, waiting: Option<WaitReason>) {
        if let Some(session) = &mut self.session {
            session.stage = stage;
            session.waiting = waiting;
        }
        self.store_unsaved_calls();
        self.save();
        let now = self.clock.now_unix_ms();
        let cost = self.store.month_cost(now).unwrap_or(MonthCost {
            usd: 0.0,
            unknown_calls: 0,
        });
        let session = self.session.as_ref();
        let phase_id = session.and_then(|s| {
            let phase = s.plan.as_ref()?.phases.get(s.phase_index)?;
            Some(phase.id.clone())
        });
        // A trial that waits for a knob also does so once every phase is done.
        let waits_for_knob = waiting == Some(WaitReason::KnobNotOffered);
        let mut missing_knobs =
            if stage == Stage::Stopped || (phase_id.is_none() && !waits_for_knob) {
                Vec::new()
            } else {
                self.missing_knobs.clone()
            };
        if stage != Stage::Stopped {
            let waited_for = self.deferred_missing.iter().chain(&self.slot_missing);
            for knob in waited_for.chain(&self.trial_missing) {
                if !missing_knobs.contains(knob) {
                    missing_knobs.push(knob.clone());
                }
            }
        }
        let status = BrainStatus {
            stage,
            goal: session.map(|s| s.goal),
            test_mode: session.map(|s| s.test_mode),
            phase_id,
            last_explain: self.last_explain.clone(),
            month_cost_usd: cost.usd,
            cost_unknown_calls: cost.unknown_calls,
            calls_today: self.store.calls_on_day(now).unwrap_or(0),
            waiting,
            consult_pace: self.pace.current(),
            trial_waits: self.extending || self.deferred_waits() || self.limit_trial_waits(),
            awake_lock_missing: self.lock_given_up,
            idle_test_possible: self.gate.is_some(),
            idle_test_for_trial: self.status_idle_test_for_trial(),
            idle_test_after_return: self.status_idle_test_after_return(),
            limit_trials_stopped: session.is_some_and(|s| s.limit_trials_stopped),
            missing_knobs,
            limit_trial_wait: self.limit_trial_note(),
            loads_held: self.held_note(),
            history_trouble: self.history_note(),
            trial_trouble: self.trial_trouble_note(),
            stopped_crash: self.stopped_crash_note(),
            language: self.cfg.language(),
            model_explain: self.model_explain.clone(),
            kept_loads: self.kept_loads_note(),
            kept_gain: self.gain_note(),
            gain_measurement: self.gain_measurement(),
            trial_minutes: self.trial_minutes(),
        };
        self.status.send_if_modified(|current| {
            let changed = *current != status;
            *current = status;
            changed
        });
    }

    /// Number of cores reported by the processor layout, if known.
    pub(super) fn layout_cores(&self) -> Option<u32> {
        (!self.cores.is_empty()).then(|| u32::try_from(self.cores.len()).unwrap_or(u32::MAX))
    }

    /// Whether the pending trial is an idle test.
    pub(super) fn is_idle_test(&self) -> bool {
        self.session
            .as_ref()
            .and_then(|s| s.trial.as_ref())
            .is_some_and(|t| t.idle_test)
    }

    /// Notes how far the kernel log has been looked at: to when the look
    /// began, so that nothing logged during it is skipped, and past what it
    /// found, so that nothing is found a second time.
    fn checked_log(&mut self, began_ms: u64, found: &[KernelError]) {
        let newest = found.iter().map(|e| e.at_unix_ms).max().unwrap_or(0);
        if let Some(session) = &mut self.session {
            // The log is asked for entries at or after this.
            session.last_check_ms = newest.max(began_ms).saturating_add(1);
        }
    }

    /// The candidate of the pending trial is off the hardware again.
    fn forget_apply(&mut self) {
        if let Some(trial) = self.session.as_mut().and_then(|s| s.trial.as_mut()) {
            trial.applied_ms = None;
            trial.applied_boot = None;
            trial.candidate_id = None;
            trial.apply_unconfirmed = false;
        }
    }

    fn record_window(&self, window: &WindowSummary) {
        if let Err(e) = self.store.record_window(window, self.clock.now_unix_ms()) {
            eprintln!("brain: cannot record a window: {e}");
        }
    }

    fn record_trials(&mut self, changes: &[KnobChange], outcome: TrialOutcome) {
        self.record_measured(changes, outcome, None);
    }

    /// Records `changes` with `outcome`; `measured` goes with the limits among
    /// them, whose cost it is.
    fn record_measured(
        &mut self,
        changes: &[KnobChange],
        outcome: TrialOutcome,
        measured: Option<&Measured>,
    ) {
        let Some(session) = &self.session else {
            return;
        };
        let at_unix_ms = self.clock.now_unix_ms();
        for change in changes {
            self.trial_records.push(TrialRecord {
                goal: session.outdated_plan_of.unwrap_or(session.goal),
                knob: change.knob.clone(),
                value: change.value,
                outcome,
                at_unix_ms,
                measured: measured.filter(|_| is_ceiling(&change.knob)).cloned(),
                loads: match outcome {
                    TrialOutcome::Passed => self.loads_passed(change),
                    _ => None,
                },
            });
        }
    }

    fn note_verdict(&mut self, candidate_id: Option<&str>) {
        if let (Some(session), Some(id)) = (&mut self.session, candidate_id) {
            session.last_judged_candidate_id = Some(id.to_owned());
        }
    }

    /// Blames an unattributed failure (crash, MCE, wrong computation or crash
    /// of the load) of a limit trial on kept curve-optimizer and raised boost
    /// values, using the values stored before apply.
    pub(super) fn blame_limit_failure(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        outcome: TrialOutcome,
    ) {
        let mut direct_failed = Vec::new();
        let mut direct_interrupted = Vec::new();
        let mut trial_off_factory = false;
        for c in &trial.changes {
            if is_ceiling(&c.knob) {
                trial_off_factory |= is_boost_knob(&c.knob) && is_off_factory(trial, c);
                direct_failed.push(c.clone());
            } else if c.knob.as_str().starts_with("cpu.co.") {
                let off_factory = trial
                    .limit_factory
                    .get(&c.knob)
                    .is_none_or(|&f| c.value < f);
                if off_factory {
                    trial_off_factory = true;
                    direct_failed.push(c.clone());
                } else {
                    direct_interrupted.push(c.clone());
                }
            }
        }
        self.record_trials(&direct_failed, outcome);
        self.record_trials(&direct_interrupted, TrialOutcome::Interrupted);
        self.record_other_changes(trial, knobs, outcome);
        let failures = self.session.as_mut().map_or(0, |session| {
            session.limit_failures = session.limit_failures.saturating_add(1);
            session.limit_failures
        });
        let kept_still_active = trial.limit_kept.iter().any(|k| {
            match trial.changes.iter().find(|c| c.knob == k.knob) {
                Some(tc) => is_off_factory(trial, tc),
                None => true,
            }
        });
        let nothing_to_step_back = !kept_still_active && !trial_off_factory;
        // With a fan or GPU value off factory under test the failure is not
        // one at factory settings.
        let at_factory = nothing_to_step_back && !other_value_off_factory(trial, knobs, outcome);
        if at_factory || failures >= MAX_LIMIT_FAILURES {
            self.stop_limit_trials(None);
        }
        if nothing_to_step_back {
            return;
        }
        let target = {
            let Some(session) = &mut self.session else {
                return;
            };
            let target = if session.limit_crash_streak == 0 {
                StepBackTarget::Margin
            } else {
                StepBackTarget::Factory
            };
            session.limit_crash_streak = session.limit_crash_streak.saturating_add(1);
            target
        };
        for change in &trial.limit_kept {
            if let Some(tc) = trial.changes.iter().find(|c| c.knob == change.knob) {
                // The trial's own value was already recorded above; queue its
                // margin/factory debt only when the trial value was off factory.
                if is_off_factory(trial, tc) {
                    self.queue_owed_step_back(&tc.knob, tc.value, target);
                }
            } else {
                self.owe_step_back_with(&change.knob, change.value, outcome, target);
            }
        }
    }

    /// No limit trial is made any more until the user starts again; `stop` is
    /// why, where it was not over the values of the trials.
    pub(super) fn stop_limit_trials(&mut self, stop: Option<SpeedStop>) {
        if let Some(session) = &mut self.session {
            let was_stopped = std::mem::replace(&mut session.limit_trials_stopped, true);
            if stop.is_some() {
                session.speed.stop = stop;
            }
            let raised = session.raised_boost();
            let said = limit_stop_message(self.cfg.lang, stop, raised);
            let before = self.last_explain.replace(said);
            if !was_stopped {
                self.model_explain = before;
            }
        }
    }

    /// While limit trials are stopped nothing would show any more that a boost
    /// kept above factory is what fails: it goes back to factory, without
    /// being recorded as failed.
    async fn owe_raised_boost(&mut self) {
        let stopped = self
            .session
            .as_ref()
            .is_some_and(|s| s.limit_trials_stopped);
        if !self.real_hardware || !stopped {
            return;
        }
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            // The next step looks again.
            Err(e) => return eprintln!("brain: cannot look at the kept boost: {e}"),
        };
        let raised = |k: &&KnobState| is_boost_knob(&k.spec.id) && k.lkg > k.factory;
        for knob in knobs.iter().filter(raised) {
            self.queue_owed_step_back(&knob.spec.id, knob.lkg, StepBackTarget::Factory);
        }
    }

    /// Records the values of a failed limit trial that are neither a CPU
    /// limit nor a curve-optimizer value: as failed if they moved away from
    /// stability, otherwise as interrupted.
    pub(super) fn record_other_changes(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        outcome: TrialOutcome,
    ) {
        let (failed, others): (Vec<_>, Vec<_>) = trial
            .changes
            .iter()
            .filter(|c| !c.knob.as_str().starts_with("cpu."))
            .cloned()
            .partition(|c| failed_other_value(trial, c, knobs, outcome));
        self.record_trials(&failed, outcome);
        self.record_trials(&others, TrialOutcome::Interrupted);
    }

    /// Counts a failed raise of `gpu.power_limit_w` (crash, MCE, wrong
    /// computation, crash of the load or GPU error) for the brake.
    pub(super) fn note_gpu_power_failure(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        outcome: TrialOutcome,
    ) {
        if !matches!(
            outcome,
            TrialOutcome::Crashed
                | TrialOutcome::Mce
                | TrialOutcome::ComputeMismatch
                | TrialOutcome::LoadCrashed
                | TrialOutcome::NvidiaXid
        ) {
            return;
        }
        let raised = trial.changes.iter().any(|c| {
            let kept = trial
                .base
                .get(&c.knob)
                .copied()
                .or_else(|| knobs.iter().find(|k| k.spec.id == c.knob).map(|k| k.lkg));
            c.knob.as_str() == GPU_POWER_LIMIT && kept.is_some_and(|kept| c.value > kept)
        });
        if raised && let Some(session) = &mut self.session {
            session.gpu_power_return_failures = session.gpu_power_return_failures.saturating_add(1);
        }
    }
}

pub(super) const GPU_POWER_LIMIT: &str = "gpu.power_limit_w";

/// How many failed limit trials stop further ones, whatever each of them held.
const MAX_LIMIT_FAILURES: u32 = 3;

/// What the user is told while limit trials are stopped; `stop` is why, where
/// it was not over the values of the trials, and `raised` says whether boost
/// was above factory.
fn limit_stop_message(lang: Lang, stop: Option<SpeedStop>, raised: bool) -> String {
    let why = match (lang, stop) {
        (Lang::Tr, Some(SpeedStop::FactoryCrash)) => {
            "sınır denemeleri durduruldu: hız fabrika değerlerinde ölçülürken bilgisayar fabrika ayarlarında iki kez çöktü; yani sorun denenen ayarlardan değil"
        }
        (Lang::En, Some(SpeedStop::FactoryCrash)) => {
            "limit trials stopped: the computer crashed twice at factory settings, while its speed was measured there, so the tried settings are not the cause"
        }
        (Lang::Tr, Some(SpeedStop::FactoryFailure)) => {
            "sınır denemeleri durduruldu: hız fabrika değerlerinde ölçülürken ya da sınırlar fabrika değerindeyken denenirken bilgisayar fabrika ayarlarında iki kez başarısız oldu (çöktü, aşırı ısındı, donanım hatası verdi, yanlış hesap yaptı ya da test yükü çöktü); yani sorun denenen ayarlardan değil"
        }
        (Lang::En, Some(SpeedStop::FactoryFailure)) => {
            "limit trials stopped: the computer failed twice at factory settings, while its speed was measured there or while limits were tried at their factory value (it crashed, overheated, raised a hardware error or computed wrongly, or the test load crashed), so the tried settings are not the cause"
        }
        (Lang::Tr, Some(SpeedStop::Unmeasured)) => {
            "sınır denemeleri durduruldu: iki denemede de hız ölçülemedi, bu yüzden denenen ayarların hıza etkisi bilinemiyor"
        }
        (Lang::En, Some(SpeedStop::Unmeasured)) => {
            "limit trials stopped: the speed could not be measured in two trials, so what the tried settings cost cannot be told"
        }
        (Lang::Tr, None) => {
            "sınır denemeleri durduruldu: denemeler birkaç kez başarısız oldu ya da biri işlemcinin fabrika gerilim ayarlarında başarısız oldu (bilgisayar çöktü, donanım hatası verdi, yanlış hesap yaptı ya da test yükü çöktü)"
        }
        (Lang::En, None) => {
            "limit trials stopped after repeated failures, or after a failure at the CPU's factory voltage settings (the computer crashed, raised a machine check or computed wrongly, or the test load crashed)"
        }
    };
    let boost = match (lang, raised) {
        (_, false) => "",
        (Lang::Tr, true) => {
            " Fabrika değerinin üstüne çıkarılmış olan boost'un bunda payı olabilir; o da fabrika değerine geri alınır."
        }
        (Lang::En, true) => {
            " Boost was raised above factory and may have a part in it; it goes back to factory too."
        }
    };
    let again = match lang {
        Lang::Tr => "Ayarlamayı yeniden başlattığınızda (Başlat komutu) yeniden denenir.",
        Lang::En => "They are tried again once you start tuning anew (the start command).",
    };
    format!("{why}.{boost} {again}")
}

/// Whether `changes` is a limit trial: one of them changes a CPU limit knob
/// and is not itself a boost raise.
pub(super) fn is_limit_trial(changes: &[KnobChange], knobs: &[KnobState]) -> bool {
    changes
        .iter()
        .any(|c| is_ceiling(&c.knob) && !is_boost_raise(c, knobs))
}

/// Whether `change` raises boost above both factory and the kept value.
fn is_boost_raise(change: &KnobChange, knobs: &[KnobState]) -> bool {
    is_boost_knob(&change.knob)
        && knobs
            .iter()
            .find(|k| k.spec.id == change.knob)
            .is_some_and(|k| raises_boost(k.factory, k.lkg, change.value))
}

/// Whether a failed limit trial records this value of another module than the
/// CPU as failed: it moved away from stability. As for any trial, a crash
/// blames what cannot be judged.
fn failed_other_value(
    trial: &PendingTrial,
    change: &KnobChange,
    knobs: &[KnobState],
    outcome: TrialOutcome,
) -> bool {
    knobs
        .iter()
        .find(|k| k.spec.id == change.knob)
        .map_or(outcome == TrialOutcome::Crashed, |k| {
            let from = trial.base.get(&change.knob).unwrap_or(&k.lkg);
            moved_away(&k.spec, *from, change.value)
        })
}

/// Whether the trial holds a value of another module than the CPU that is off
/// factory and is recorded as failed. Only such a value counts: it is barred,
/// while a kept one, or one on its way back to factory, says nothing about
/// what made the trial fail.
fn other_value_off_factory(
    trial: &PendingTrial,
    knobs: &[KnobState],
    outcome: TrialOutcome,
) -> bool {
    trial
        .changes
        .iter()
        .filter(|c| !c.knob.as_str().starts_with("cpu."))
        .any(|c| {
            failed_other_value(trial, c, knobs, outcome)
                && knobs
                    .iter()
                    .find(|k| k.spec.id == c.knob)
                    .is_none_or(|k| moved_away(&k.spec, k.factory, c.value))
        })
}

/// Kept CO values off factory and boost values kept above factory.
pub(super) fn blameable_kept(knobs: &[KnobState]) -> Vec<KnobChange> {
    knobs
        .iter()
        .filter(|k| {
            (k.spec.id.as_str().starts_with("cpu.co.") && moved_away(&k.spec, k.factory, k.lkg))
                || (is_boost_knob(&k.spec.id) && k.lkg > k.factory)
        })
        .map(|k| KnobChange {
            knob: k.spec.id.clone(),
            value: k.lkg,
        })
        .collect()
}

/// Whether `change` is on the unsafe side of its factory value: above factory
/// for boost knobs, below factory for curve-optimizer knobs.
fn is_off_factory(trial: &PendingTrial, change: &KnobChange) -> bool {
    trial.limit_factory.get(&change.knob).is_none_or(|&f| {
        if is_boost_knob(&change.knob) {
            change.value > f
        } else {
            change.value < f
        }
    })
}

/// Shared decision-time and apply-time brake checks for stopped limit trials
/// and values whose loads ended the program (both real hardware only) and
/// `gpu.power_limit_w` raises (all hardware, including the simulator). While
/// limit trials are stopped boost is not raised either: it would go back.
pub(super) fn brake_refusal(
    session: &Session,
    real_hardware: bool,
    changes: &[KnobChange],
    knobs: &[KnobState],
) -> Vec<(KnobChange, RejectReason)> {
    let limit_stopped = real_hardware && session.limit_trials_stopped;
    let held = real_hardware && deaths::held_after_deaths(session, changes);
    let mut out = Vec::new();
    for change in changes {
        if held {
            out.push((change.clone(), RejectReason::LoadEndsProgram));
        } else if limit_stopped && is_ceiling(&change.knob) {
            out.push((change.clone(), RejectReason::LimitTrialsStopped));
        } else if gpu_raises_stopped(session)
            && change.knob.as_str() == GPU_POWER_LIMIT
            && knobs
                .iter()
                .find(|k| k.spec.id == change.knob)
                .is_some_and(|k| change.value > k.lkg)
        {
            out.push((change.clone(), RejectReason::GpuPowerLimitRaiseStopped));
        }
    }
    out
}

/// Whether raising the GPU's power limit failed too often.
pub(super) fn gpu_raises_stopped(session: &Session) -> bool {
    session.gpu_power_return_failures >= 2
}

pub(super) fn is_brake_reason(reason: &RejectReason) -> bool {
    matches!(
        reason,
        RejectReason::LimitTrialsStopped
            | RejectReason::GpuPowerLimitRaiseStopped
            | RejectReason::LoadEndsProgram
    )
}

/// Whether `id` is a power, boost or temperature ceiling of the CPU: any of
/// its knobs but a curve-optimizer one.
pub(crate) fn is_ceiling(id: &KnobId) -> bool {
    aituner_schema::limits::is_cpu_limit(id)
}

/// Knobs of the current phase that are not currently offered by `offered`.
pub(super) fn missing_phase_knobs(session: &Session, offered: &[KnobState]) -> Vec<KnobId> {
    let Some(phase) = session
        .plan
        .as_ref()
        .and_then(|p| p.phases.get(session.phase_index))
    else {
        return Vec::new();
    };
    phase
        .knobs
        .iter()
        .filter(|id| !session.done_knobs.contains(*id))
        .filter(|id| !offered.iter().any(|k| &k.spec.id == *id))
        .cloned()
        .collect()
}

/// Knobs named by any phase of `plan` that are not currently offered.
pub(super) fn missing_plan_knobs(
    plan: &aituner_schema::Plan,
    offered: &[KnobState],
) -> Vec<KnobId> {
    let mut missing = Vec::new();
    for knob in plan.phases.iter().flat_map(|p| &p.knobs) {
        if !offered.iter().any(|k| &k.spec.id == knob) && !missing.contains(knob) {
            missing.push(knob.clone());
        }
    }
    missing
}

/// Whether `reasons` contains an urgent error/event reason that must not be
/// delayed while a knob of the current phase is missing.
pub(super) fn has_urgent_reason(reasons: &[ConsultReason]) -> bool {
    reasons.iter().any(|r| {
        matches!(
            r,
            ConsultReason::ErrorEvent
                | ConsultReason::Crash
                | ConsultReason::Thermal
                | ConsultReason::Monitoring
        )
    })
}

fn add_reason(reasons: &mut Vec<ConsultReason>, reason: ConsultReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}
