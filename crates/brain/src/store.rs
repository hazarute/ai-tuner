//! The history kept in SQLite: model calls, plans, decisions, trials,
//! measurement windows and the state of the running session.
//!
//! API keys are never written here.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::iter::once;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use aituner_ai::check::{DecisionReview, RejectReason, Rejected};
use aituner_ai::context::{
    ConsultReason, EventBrief, KernelErrorBrief, Measured, TrialOutcome, TrialRecord, WindowSummary,
};
use aituner_ai::{CallFailure, CallRecord, NotRunReason, PassedLoads};
use aituner_schema::{
    Decision, Event, EventKind, Goal, KernelErrorKind, KnobChange, KnobId, PatternKind, Plan,
    Stage, TestMode, WaitReason,
};
use aituner_stress::WORKLOAD_VERSION;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::bench::BenchRun;
use crate::executor::is_ceiling;

/// Version 4 keeps which loads a value passed, and version 3 what a trial
/// measured. Version 2 added the verdicts of the model exam to version 1.
const SCHEMA_VERSION: i64 = 4;
/// The last version without the loads.
const LOADLESS_VERSION: i64 = 3;
/// The last version without measurements.
const UNMEASURED_VERSION: i64 = 2;
/// The oldest version that is carried over to the current one.
const FIRST_VERSION: i64 = 1;
/// Name of the database inside the data directory.
const HISTORY_FILE: &str = "history.db";
/// The history and its directory are for the user alone.
const FILE_MODE: u32 = 0o600;
const DIRECTORY_MODE: u32 = 0o700;

const SCHEMA: &str = "
CREATE TABLE llm_calls (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    provider TEXT NOT NULL,
    model TEXT,
    purpose TEXT NOT NULL,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    cost_usd REAL,
    request_json TEXT NOT NULL,
    response_text TEXT NOT NULL,
    ok INTEGER NOT NULL,
    failure TEXT,
    http_status INTEGER
);
CREATE TABLE plans (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    goal TEXT NOT NULL,
    json TEXT NOT NULL
);
CREATE TABLE decisions (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    json TEXT NOT NULL,
    review_json TEXT NOT NULL
);
CREATE TABLE trials (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    goal TEXT NOT NULL,
    knob TEXT NOT NULL,
    value INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    measured TEXT,
    loads TEXT,
    workload_version INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE windows (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    phase_id TEXT NOT NULL,
    json TEXT NOT NULL,
    workload_version INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE baseline (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    at_factory INTEGER NOT NULL,
    json TEXT NOT NULL,
    workload_version INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE session (
    key TEXT PRIMARY KEY,
    json TEXT NOT NULL
);
";

/// Added in version 2. Also run when a version 1 database is carried over.
const QUALIFICATIONS: &str = "
CREATE TABLE IF NOT EXISTS qualifications (
    id INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    passed INTEGER NOT NULL,
    summary TEXT NOT NULL,
    real_hardware INTEGER NOT NULL DEFAULT 0
);
";

/// The one row of the `session` table.
const SESSION_KEY: &str = "current";

/// Why the history could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("history database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("history record: {0}")]
    Json(#[from] serde_json::Error),
    #[error("history database has unknown schema version {0}")]
    Version(i64),
    #[error("cannot create the history directory {}: {source}", path.display())]
    Directory {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
}

/// Money spent on model calls in one month.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonthCost {
    /// Sum over the calls whose price is known.
    pub usd: f64,
    /// Calls without a known price.
    pub unknown_calls: u32,
}

/// Where a model stands with the exam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Never examined, so the exam is due.
    Unexamined,
    Passed,
    /// The latest exam was failed: no new one is given unless the user asks.
    Failed,
}

/// The verdict of one exam of a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qualification {
    pub at_ms: u64,
    pub provider: String,
    pub model: String,
    pub passed: bool,
    pub summary: String,
}

/// Everything the brain needs to carry on after a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// The version of the loads that every speed and every finished run in
    /// here was made with. The session is always stored whole, and those of
    /// another version are left behind as it is read.
    #[serde(default = "first_workload")]
    pub workload_version: u32,
    pub goal: Goal,
    pub test_mode: TestMode,
    pub user_stopped: bool,
    /// The computer crashed and the brain heard of it while tuning was
    /// stopped; whether a kept value had to go back for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_crash: Option<bool>,
    #[serde(default)]
    pub goal_pending: bool,
    /// Reset identity observed when the pending Start was requested.
    #[serde(default)]
    pub goal_pending_reset: Option<String>,
    /// The user has chosen anew, and the plan is only still there because the
    /// daemon may have a crash to tell of: that is blamed by what the plan's
    /// trials say. This is the goal they were made for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outdated_plan_of: Option<Goal>,
    pub plan: Option<Plan>,
    pub phase_index: usize,
    pub done_knobs: Vec<KnobId>,
    pub last_event_seq: Option<u64>,
    /// The last start after no orderly shutdown that the daemon told of, as
    /// taken up by the finished runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unclean_start_id: Option<String>,
    /// The boot in which the brain works with this session. It is taken away
    /// when the brain ends in an orderly way: found in another boot, the
    /// computer went down under it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_in: Option<String>,
    /// The boot in which the daemon's log was last taken up, to
    /// `last_event_seq`: what it logged since is of the same boot if that is
    /// still the present one. Unlike `running_in` it stays when the brain ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard_in: Option<String>,
    /// Paid calls that the table of the calls did not take, without their
    /// texts. Nothing more is asked before it takes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsaved_calls: Vec<UnsavedCall>,
    /// The curve-optimizer values that were on in the last minutes without
    /// being those kept now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tried_co: Vec<TriedCo>,
    /// The limit trial in the slot took the daemon down again and again: none
    /// is tried until the user has been seen or asks for the test, also by a
    /// brain that starts anew.
    #[serde(default)]
    pub slot_held: bool,
    /// A trial that fitted no pause of the user let the due re-test go first:
    /// the re-test keeps that turn until it is made, whatever became of the
    /// trial.
    #[serde(default)]
    pub retest_first: bool,
    /// The run under load that is being made, stored before it begins and
    /// taken away when it is over: found by a brain that starts, the program
    /// ended in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loading: Option<LoadMark>,
    /// The values whose tries under load ended with the program, or with the
    /// daemon alone, while the computer went on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub load_deaths: Vec<LoadDeaths>,
    /// The curve-optimizer knobs whose end at this kept value was refused
    /// once, because a step below it was never judged. It is not again,
    /// whatever came since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finish_asked: Vec<KnobChange>,
    /// The reports of the daemon that the model was asked over and that may
    /// come again at each of its starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub told_reports: Vec<EventKind>,
    /// How often a load of the baseline ended the program, the daemon or the
    /// computer, since the user started or it was last measured.
    #[serde(default)]
    pub baseline_deaths: u32,
    /// Tries of the baseline that ended without one although nothing died.
    #[serde(default)]
    pub baseline_repeats: Repeats,
    pub last_consult_ms: u64,
    pub next_consult_minutes: Option<u32>,
    pub last_check_ms: u64,
    pub pending_reasons: Vec<ConsultReason>,
    pub pending_events: Vec<EventBrief>,
    pub pending_rejections: Vec<Rejected>,
    pub trial: Option<PendingTrial>,
    /// A trial that got no use to be judged by, so it was taken back and
    /// recorded as untested. It is tried again, from the beginning, when the
    /// computer has been used enough, unless the model decides otherwise.
    #[serde(default)]
    pub deferred_trial: Option<PendingTrial>,
    /// A limit trial that waits for the computer to be idle or for the user
    /// to ask for the test. It runs as `trial` and comes back here when its
    /// run is cut by something that says nothing about its values.
    #[serde(default)]
    pub load_trial: Option<PendingTrial>,
    /// [`LimitAttempt::after`] as an earlier version stored it, beside the
    /// trial. Taken over by the trial when the session is loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_attempt_after: Option<u64>,
    /// How often the model has been asked at once over an attempt of a limit
    /// trial that could not be carried out, whatever its values, since a
    /// limit trial last got a verdict or the user last started.
    #[serde(default)]
    pub limit_break_asks: u32,
    /// The model was asked at once over a trial that the user's returns keep
    /// from its runs, whatever its values, since a trial last got a verdict or
    /// the user last started. Later questions wait for their time.
    #[serde(default)]
    pub returns_asked: bool,
    /// The trials that could not be carried out since the last one that was.
    #[serde(default)]
    pub untried: Untried,
    /// What the model was told of the user's returns since then: by the minutes
    /// that a run needs, the longest pause that was too short for it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub returns_told: BTreeMap<u32, u32>,
    /// Trials that were pending, not on the hardware, when `trial` was needed
    /// for another one. Each is taken up again when `trial` is free.
    #[serde(default)]
    pub held_trials: Vec<PendingTrial>,
    /// Values of the passed trials that tested the kept curve-optimizer values
    /// on their way: the daemon's report of such a promote asks for no test.
    #[serde(default)]
    pub rechecked_promotes: Vec<BTreeMap<KnobId, i32>>,
    /// Kept values that failed (a machine check, a wrong computation or a
    /// crash of the computer) and are still to be stepped back, oldest first.
    #[serde(default)]
    pub owed_step_backs: Vec<OwedStepBack>,
    /// An owned candidate still to be taken back, even if the trial is over.
    #[serde(default)]
    pub candidate_cleanup: Option<CandidateCleanup>,
    /// The last owned attempt with a verdict, even if a late crash is reported.
    #[serde(default)]
    pub last_judged_candidate_id: Option<String>,
    /// The values of the trials that passed and were kept, whose promote the
    /// daemon has not been heard to report yet: the event of such a promote
    /// was judged already. A kept raise of a ceiling the daemon reports
    /// without one of these is a raise nobody judged.
    #[serde(default)]
    pub judged_promotes: Vec<BTreeMap<KnobId, i32>>,
    /// The highest clock a tested boost raise has reached.
    #[serde(default)]
    pub boost_best_mhz: Option<i32>,
    /// A boost raise brought no higher clock, or its clock could not be read:
    /// boost is not raised further.
    #[serde(default)]
    pub boost_plateau: bool,
    /// A power, boost or temperature ceiling changed since the kept
    /// curve-optimizer values were last tested: they are tested again, with
    /// loads that tell a wrong result, once every phase is done and the user
    /// is away.
    #[serde(default)]
    pub co_recheck: bool,
    /// The runs of that test that were finished in the pauses of the user so
    /// far, and the state they were made in.
    #[serde(default)]
    pub co_recheck_runs: FinishedRuns,
    /// That test, still due, came to no end of its own.
    #[serde(default)]
    pub co_recheck_hold: RetestHold,
    /// That test is under way. Stays set in the store if the computer went
    /// down during it.
    #[serde(default)]
    pub co_recheck_running: bool,
    /// The boot in which `co_recheck_running` was set, where it can be told.
    #[serde(default)]
    pub co_recheck_boot: Option<String>,
    /// The kept values that test is loading, or is due to load. A crash during
    /// it, or before it, is blamed on these whatever the daemon offers then.
    #[serde(default)]
    pub co_recheck_kept: Vec<KnobChange>,
    /// Knobs the due test is through with: it stays due only for a core that
    /// was not offered while the others were tested.
    #[serde(default)]
    pub co_recheck_done: Vec<KnobId>,
    /// While a test runs, the due values of the cores it cannot load.
    #[serde(default)]
    pub co_recheck_absent: Vec<KnobChange>,
    /// A limit changed while that test ran: however it ends, also by a crash,
    /// it is due for every kept value again.
    #[serde(default)]
    pub co_recheck_reopened: bool,
    /// The kept value of every tuned core as it was last seen, also of one
    /// that is not offered now. Only kept on real hardware.
    #[serde(default)]
    pub co_seen: Vec<SeenCo>,
    /// The boot in which the knobs were last read, where it can be told.
    #[serde(default)]
    pub co_seen_boot: Option<String>,
    /// Unattributed limit-trial failures (crash, MCE, wrong computation) in a
    /// row without a passed limit trial in between.
    #[serde(default)]
    pub limit_crash_streak: u32,
    /// Limit trials are stopped until the user starts again because they
    /// failed repeatedly or one failed with every CPU voltage at factory.
    #[serde(default)]
    pub limit_trials_stopped: bool,
    /// Failed limit trials that blamed no named core since the user started;
    /// the third stops limit trials. No passed trial takes it back.
    #[serde(default)]
    pub limit_failures: u32,
    /// Failed raises of `gpu.power_limit_w` (crash, MCE, wrong computation,
    /// GPU error) without a passed trial of that knob in between.
    #[serde(default)]
    pub gpu_power_return_failures: u32,
    /// What is known of the speed at factory values, and how measuring it went.
    #[serde(default)]
    pub speed: SpeedState,
    /// What the kept curve-optimizer values gain, and how measuring it went.
    #[serde(default)]
    pub gain: GainState,
    pub invalid_answers: u32,
    pub rejected_only_consults: u32,
    /// Consultations in a row that led to nothing but another phase, reached
    /// by a revision of the plan: no trial, no knob finished. After a few the
    /// next consultation waits for its time.
    #[serde(default)]
    pub revision_only_consults: u32,
    /// Consultations in a row whose only reason was the time and that led to
    /// nothing: no trial, no knob finished for the first time, no move to
    /// another phase and no change of the plan beyond its wording. A refusal
    /// by the brain's own checks does not end it; the quick repeats after
    /// one neither add to it nor end it. The wait for the next one grows
    /// with it, as the user's pace says.
    #[serde(default)]
    pub idle_consults: u32,
    /// When the log and the daemon's events were last looked at while the
    /// consultation was not yet due.
    #[serde(default)]
    pub last_look_ms: u64,
    pub factory_reset_seen: bool,
    /// The failed verdict (its row) the user started again over, which allows
    /// one more exam while that verdict is still the latest of the pair.
    #[serde(default)]
    pub retry_exam: Option<i64>,
    pub stage: Stage,
    pub waiting: Option<WaitReason>,
}

/// What was stored before the loads had a version.
fn first_workload() -> u32 {
    1
}

impl Session {
    /// The session of a first start: no plan, nothing seen yet.
    pub fn new(goal: Goal, test_mode: TestMode) -> Self {
        Self {
            workload_version: WORKLOAD_VERSION,
            goal,
            test_mode,
            user_stopped: false,
            stopped_crash: None,
            goal_pending: false,
            goal_pending_reset: None,
            outdated_plan_of: None,
            plan: None,
            phase_index: 0,
            done_knobs: Vec::new(),
            last_event_seq: None,
            unclean_start_id: None,
            running_in: None,
            heard_in: None,
            unsaved_calls: Vec::new(),
            tried_co: Vec::new(),
            slot_held: false,
            retest_first: false,
            loading: None,
            load_deaths: Vec::new(),
            finish_asked: Vec::new(),
            told_reports: Vec::new(),
            baseline_deaths: 0,
            baseline_repeats: Repeats::default(),
            last_consult_ms: 0,
            next_consult_minutes: None,
            last_check_ms: 0,
            pending_reasons: Vec::new(),
            pending_events: Vec::new(),
            pending_rejections: Vec::new(),
            trial: None,
            deferred_trial: None,
            load_trial: None,
            limit_attempt_after: None,
            limit_break_asks: 0,
            returns_asked: false,
            untried: Untried::default(),
            returns_told: BTreeMap::new(),
            held_trials: Vec::new(),
            rechecked_promotes: Vec::new(),
            owed_step_backs: Vec::new(),
            candidate_cleanup: None,
            last_judged_candidate_id: None,
            judged_promotes: Vec::new(),
            boost_best_mhz: None,
            boost_plateau: false,
            co_recheck: false,
            co_recheck_runs: FinishedRuns::default(),
            co_recheck_hold: RetestHold::default(),
            co_recheck_running: false,
            co_recheck_boot: None,
            co_recheck_kept: Vec::new(),
            co_recheck_done: Vec::new(),
            co_recheck_absent: Vec::new(),
            co_recheck_reopened: false,
            co_seen: Vec::new(),
            co_seen_boot: None,
            limit_crash_streak: 0,
            limit_trials_stopped: false,
            limit_failures: 0,
            gpu_power_return_failures: 0,
            speed: SpeedState::default(),
            gain: GainState::default(),
            invalid_answers: 0,
            rejected_only_consults: 0,
            revision_only_consults: 0,
            idle_consults: 0,
            last_look_ms: 0,
            factory_reset_seen: false,
            retry_exam: None,
            stage: Stage::Stopped,
            waiting: None,
        }
    }

    /// Makes a test of every kept value due.
    pub(crate) fn make_recheck_due(&mut self) {
        self.co_recheck = true;
        self.co_recheck_reopened = self.co_recheck_running;
        self.co_recheck_done.clear();
        self.co_recheck_runs = FinishedRuns::default();
        self.co_recheck_hold.make_due();
    }

    /// Sets the mark of a test of the kept values that is under way, with
    /// the values it loads and the due ones it cannot load.
    pub(crate) fn mark_recheck_running(
        &mut self,
        boot: Option<String>,
        kept: Vec<KnobChange>,
        absent: Vec<KnobChange>,
    ) {
        self.co_recheck_running = true;
        self.co_recheck_reopened = false;
        self.co_recheck_boot = boot;
        self.co_recheck_kept = kept;
        self.co_recheck_absent = absent;
    }

    /// The test is over for the values it loaded. It stays due for those it
    /// could not load.
    pub(crate) fn finish_recheck(&mut self) {
        self.co_recheck_runs = FinishedRuns::default();
        self.co_recheck_hold = RetestHold::default();
        self.retest_first = false;
        if self.co_recheck_absent.is_empty() {
            self.co_recheck = false;
        } else {
            self.co_recheck = true;
            for change in self.co_recheck_kept.drain(..) {
                if !self.co_recheck_done.contains(&change.knob) {
                    self.co_recheck_done.push(change.knob);
                }
            }
        }
        self.clear_recheck_mark();
    }

    /// Leaves behind what was measured or finished with loads of another
    /// version: it is made again. A refusal that waits to be told and names
    /// what a value cost goes too; that of a plan may do so in its text. What a
    /// crash or an error is blamed on stays.
    fn hold_to_workload(&mut self) {
        if std::mem::replace(&mut self.workload_version, WORKLOAD_VERSION) == WORKLOAD_VERSION {
            return;
        }
        self.speed.reference = None;
        self.speed.half_reference = None;
        self.gain.result = None;
        let waiting = [&mut self.load_trial, &mut self.deferred_trial];
        let trials = self.trial.iter_mut().chain(waiting.into_iter().flatten());
        for trial in trials.chain(&mut self.held_trials) {
            trial.progress.void();
        }
        self.co_recheck_runs = FinishedRuns::default();
        self.co_recheck_done.clear();
        self.pending_rejections.retain(|refused| match refused {
            Rejected::Action { reason, .. } | Rejected::MarkDone { reason, .. } => !matches!(
                reason,
                RejectReason::KnownTooSlow { .. } | RejectReason::TooSlowForGoal { .. }
            ),
            Rejected::PlanRevision { .. } => false,
            _ => true,
        });
    }

    /// Clears the mark of the test, with what belongs to it.
    pub(crate) fn clear_recheck_mark(&mut self) {
        self.co_recheck_running = false;
        self.co_recheck_reopened = false;
        self.co_recheck_boot = None;
        // While the test is still due, the values are what a crash is
        // blamed on.
        let absent = std::mem::take(&mut self.co_recheck_absent);
        if self.co_recheck {
            self.co_recheck_kept
                .retain(|c| !absent.iter().any(|a| a.knob == c.knob));
            self.co_recheck_kept.extend(absent);
        } else {
            self.co_recheck_kept.clear();
            self.co_recheck_done.clear();
        }
    }

    /// Whether the kept value of `knob` may have been on the hardware in the
    /// boot in which the knobs were last read. It was not where that boot was
    /// seen without the knob: the daemon writes no knob it does not have.
    pub(crate) fn co_was_on(&self, knob: &KnobId) -> bool {
        let seen = self.co_seen.iter().find(|seen| seen.knob == *knob);
        let then = seen.and_then(|seen| seen.boot.as_ref());
        then.is_none() || self.co_seen_boot.is_none() || then == self.co_seen_boot.as_ref()
    }

    /// The due values, as they were last seen or stored, of knobs that are not
    /// in `offered`.
    pub(crate) fn co_away(&self, offered: impl Fn(&KnobId) -> bool) -> Vec<KnobChange> {
        let mut away = self.co_recheck_kept.clone();
        for seen in &self.co_seen {
            if !away.iter().any(|c| c.knob == seen.knob) {
                away.push(seen.change());
            }
        }
        away.retain(|c| !self.co_recheck_done.contains(&c.knob) && !offered(&c.knob));
        away
    }

    /// Every kept curve-optimizer value was given up, also of the knobs that
    /// are not offered: there is nothing to test.
    pub(crate) fn forget_kept_co(&mut self) {
        self.co_seen.clear();
        self.co_recheck_kept.clear();
        self.co_recheck_absent.clear();
        self.finish_recheck();
    }

    /// Forgets the plan and the progress made on it. What was learned from
    /// trials stays in the history.
    pub fn drop_plan(&mut self) {
        self.outdated_plan_of = None;
        self.retest_first = false;
        self.plan = None;
        self.phase_index = 0;
        self.done_knobs.clear();
        self.take_trial();
        // It was a trial of the plan that is gone.
        self.deferred_trial = None;
        self.load_trial = None;
        self.held_trials.clear();
        self.next_consult_minutes = None;
        self.idle_consults = 0;
        self.factory_reset_seen = false;
        // It spoke of a phase of the dropped plan.
        self.pending_reasons
            .retain(|&reason| reason != ConsultReason::PhaseStart);
    }

    /// Whether every phase of the plan has been gone through.
    pub fn is_monitoring(&self) -> bool {
        self.plan
            .as_ref()
            .is_some_and(|plan| self.phase_index >= plan.phases.len())
    }

    pub(crate) fn owned_candidate_id(&self) -> Option<&str> {
        self.candidate_cleanup
            .as_ref()
            .map(|cleanup| cleanup.id.as_str())
            .or_else(|| self.trial.as_ref()?.candidate_id.as_deref())
    }

    /// Whether boost was raised above factory since the goal was chosen or the
    /// last factory reset.
    pub(crate) fn raised_boost(&self) -> bool {
        self.boost_best_mhz.is_some() || self.boost_plateau
    }

    /// Forgets what raising boost has shown. Only under a new goal or after a
    /// factory reset, which put boost back to factory. A kept value that is
    /// lowered in another way keeps it: forgetting then would let each step
    /// down and up again climb past the point where the clock stopped.
    pub(crate) fn forget_boost_gain(&mut self) {
        self.boost_best_mhz = None;
        self.boost_plateau = false;
    }

    /// The curve-optimizer values among `changes` go on the hardware of `boot`
    /// at `now_ms`; those before them are off.
    pub(crate) fn note_co_tried(
        &mut self,
        changes: &[KnobChange],
        boot: Option<&str>,
        now_ms: u64,
    ) {
        self.end_co_tried(now_ms);
        let since = self.last_check_ms.min(now_ms);
        self.tried_co.retain(|tried| tried.on.may_show_after(since));
        let co = changes
            .iter()
            .filter(|c| c.knob.as_str().starts_with("cpu.co."));
        self.tried_co.extend(co.map(|change| TriedCo {
            change: change.clone(),
            on: TimeOn {
                boot: boot.map(str::to_owned),
                from_ms: now_ms,
                to_ms: None,
            },
            failed: false,
        }));
    }

    /// The values of the last trial are off, or kept.
    pub(crate) fn end_co_tried(&mut self, now_ms: u64) {
        for tried in &mut self.tried_co {
            tried.on.to_ms.get_or_insert(now_ms);
        }
    }

    /// `changes` were recorded as failed: an error found late is no second
    /// failure of them.
    pub(crate) fn co_tried_failed(&mut self, changes: &[KnobChange]) {
        for tried in &mut self.tried_co {
            tried.failed |= changes.contains(&tried.change);
        }
    }

    /// The limit trials that may have an attempt which is not known to be
    /// over: the running one, or the one gone back to the slot.
    pub(crate) fn attempted_trials(&mut self) -> impl Iterator<Item = &mut PendingTrial> {
        let trials = self.trial.iter_mut().chain(&mut self.load_trial);
        trials.filter(|t| t.attempt.is_some())
    }

    /// No candidate of a limit trial is on the hardware.
    pub(crate) fn end_attempts(&mut self) {
        self.attempted_trials().for_each(|t| t.attempt = None);
    }

    /// Gives the mark that an earlier version stored beside the trial to the
    /// trial it was about.
    fn adopt_attempt(&mut self) {
        let Some(after) = self.limit_attempt_after.take() else {
            return;
        };
        let candidate_id = self.owned_candidate_id().map(str::to_owned);
        let running = self.trial.as_mut().filter(|t| t.limit_trial);
        if let Some(trial) = running.or(self.load_trial.as_mut()) {
            trial.attempt.get_or_insert_with(|| LimitAttempt {
                after,
                candidate_id,
                kept: trial.limit_kept.clone(),
                factory: trial.limit_factory.clone(),
            });
        }
    }

    /// Ends the trial independently of its hardware cleanup.
    pub(crate) fn take_trial(&mut self) -> Option<PendingTrial> {
        let trial = self.trial.take()?;
        if let Some(id) = &trial.candidate_id {
            self.candidate_cleanup = Some(CandidateCleanup {
                id: id.clone(),
                failure_note: None,
            });
        }
        Some(trial)
    }
}

/// A run under load that is being made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadMark {
    /// Whether it tests what is kept, and is none of the pending trial.
    #[serde(default)]
    pub retest: bool,
    /// Whether it measures the computer as it is, before there is a plan.
    #[serde(default)]
    pub baseline: bool,
    /// Whether it measures what the kept values gain.
    #[serde(default)]
    pub gain: bool,
    pub kind: PatternKind,
    pub cpu: Option<u32>,
    /// The boot it began in, where it can be told.
    #[serde(default)]
    pub boot: Option<String>,
    /// It is over, and only whether the daemon ended in it is yet to be asked.
    #[serde(default)]
    pub over: bool,
}

impl LoadMark {
    /// Whether it is one of the pending trial.
    pub(crate) fn of_trial(&self) -> bool {
        !self.retest && !self.baseline && !self.gain
    }
}

/// How often a try of `changes` ended with the program. Getting farther than
/// ever before, or a passed trial, takes it back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoadDeaths {
    pub changes: Vec<KnobChange>,
    pub deaths: u32,
    /// They are not tried until the user was seen to come back, or asks.
    pub held: bool,
    /// The most of their runs that were finished at a time.
    pub furthest: usize,
    /// Tries that ended without a result although nothing died, or that
    /// overheated the computer.
    #[serde(skip_serializing_if = "Repeats::is_none")]
    pub repeats: Repeats,
}

/// How often in a row a load ended without a result, with nothing to blame and
/// nothing gained, or overheated the computer. Each time the next try waits
/// longer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Repeats {
    pub times: u32,
    /// When it ended last; `None` once the user asked for the test.
    pub since_ms: Option<u64>,
    /// The model has heard of it.
    pub told: bool,
    /// It was an overheat that ended it last. The model hears of each.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hot: bool,
}

/// How often a load may end without a result before the model hears of it: one
/// cut a few times by a service that somebody restarts is no news.
pub(crate) const REPEATS_TOLD: u32 = 6;
/// The longest pause before such a load is tried again.
const MAX_REPEAT_PAUSE_MS: u64 = 6 * 60 * 60 * 1000;

impl Repeats {
    fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// The load ended like that again. `true` if the model is to hear of it.
    pub(crate) fn note(&mut self, now_ms: u64) -> bool {
        self.count(now_ms, false);
        let tell = self.go_on() && !self.told;
        self.told |= tell;
        tell
    }

    /// The load overheated the computer, which the model is told each time.
    pub(crate) fn note_overheat(&mut self, now_ms: u64) {
        self.count(now_ms, true);
    }

    fn count(&mut self, now_ms: u64, hot: bool) {
        self.times = self.times.saturating_add(1);
        self.since_ms = Some(now_ms);
        self.hot = hot;
    }

    /// Whether it happened so often that it will hardly end by itself.
    pub(crate) fn go_on(&self) -> bool {
        self.times >= REPEATS_TOLD
    }

    /// How long the next try still waits at `now_ms`: `first_ms` after the
    /// first end, and twice as long after each further one. A clock that was
    /// set back does not make it wait longer.
    pub(crate) fn left_ms(&self, now_ms: u64, first_ms: u64) -> u64 {
        let Some(waited) = self.since_ms.and_then(|since| now_ms.checked_sub(since)) else {
            return 0;
        };
        let doublings = self.times.saturating_sub(1).min(32);
        let pause = first_ms.saturating_mul(1 << doublings);
        pause.min(MAX_REPEAT_PAUSE_MS).saturating_sub(waited)
    }
}

/// The kept value of a tuned core as it was last seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenCo {
    pub knob: KnobId,
    pub value: i32,
    /// The boot it was seen in, where it can be told.
    #[serde(default)]
    pub boot: Option<String>,
}

impl SeenCo {
    pub(crate) fn change(&self) -> KnobChange {
        KnobChange {
            knob: self.knob.clone(),
            value: self.value,
        }
    }
}

/// What is known of the speed at factory values, which limit trials are
/// compared with, and what came of measuring it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeedState {
    /// The last reference measured while the user was away.
    pub reference: Option<SpeedReference>,
    /// The half of a reference that was cut by the user's return.
    pub half_reference: Option<HalfReference>,
    /// A measurement of the reference that has yet to be closed. Set from
    /// before its values go on until they are off and the logs were read, so
    /// that what happens meanwhile is told from anything else.
    pub reference_run: Option<ReferenceRun>,
    /// The reference was dropped over a limit trial that overheated. One made
    /// after that says that factory is cool enough for it, and stays.
    pub remeasured_over_heat: bool,
    /// How the computer failed at factory values since the user started, while
    /// the speed was measured there or in a trial of limits at factory; the
    /// second time stops limit trials.
    pub factory_failures: Vec<TrialOutcome>,
    /// Why limit trials are stopped, where it was not over their values.
    pub stop: Option<SpeedStop>,
    /// Measurements in a row that were no verdict on the waiting trial.
    pub unclear: u32,
    /// Limit trials since the user started that ended untested because of
    /// that; the second one stops limit trials.
    pub unmeasured_trials: u32,
    /// The status tells of the last of them, until another limit trial waits.
    pub tell_unmeasured: bool,
}

impl SpeedState {
    /// How many of the two counted runs of the reference are finished.
    pub(crate) fn finished_runs(&self) -> usize {
        match (&self.reference, &self.half_reference) {
            (Some(_), _) => 2,
            (None, Some(_)) => 1,
            (None, None) => 0,
        }
    }
}

/// What the kept curve-optimizer values change against factory ones, and what
/// came of measuring it. It is about the values in `of` alone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GainState {
    /// The kept value of every curve-optimizer and CPU limit knob, as last seen.
    pub of: BTreeMap<KnobId, i32>,
    pub result: Option<Gain>,
    /// Measurements that were begun and came to no result, with the one under
    /// way: one that ends with the program is counted already.
    pub tries: u32,
    /// Those in a row that the user or a command cut. They are no `tries`.
    pub cuts: u32,
    /// Times that one could not even be begun, for a reason that may last.
    pub hindered: u32,
    /// None begins before this time.
    pub not_before_ms: u64,
    /// Why the last one came to no result.
    pub why: Option<GainTrouble>,
    /// A fan is kept slower than factory, which may be too slow for the CPU
    /// at factory: nothing is measured meanwhile.
    pub slow_fan: bool,
}

/// Why the gain was not measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GainTrouble {
    /// The user came back, a command came or the computer slept.
    Cut,
    NoResult,
    /// An error, a crash or an overheat.
    Hardware,
    /// The factory values cannot be put on.
    NoFactory,
    /// The computer cannot be kept awake.
    NotAwake,
    /// A tuned core is not offered or not known.
    NoCore,
    NoAnswer,
    LogUnread,
}

/// The same runs with the curve optimizer at factory and as it is kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gain {
    pub factory: GainReadings,
    pub kept: GainReadings,
    /// The core of the single-core run.
    pub core: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GainReadings {
    pub all_core: GainReading,
    pub single_core: GainReading,
}

/// What a counted run showed, unrounded.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GainReading {
    pub iterations_per_s: f64,
    /// The average.
    pub package_w: Option<f64>,
    /// The highest.
    pub max_temp_c: Option<f64>,
}

/// The speed at factory values. Raw readings: they hold for one boot, the
/// factory values they were taken at and runs of one length only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedReference {
    /// `None` where the boot cannot be told; it is then used once, at once.
    pub boot: Option<String>,
    /// The factory value of every CPU knob offered then.
    pub factory: BTreeMap<KnobId, i32>,
    /// The value of every cooling knob offered then that it ran with.
    #[serde(default)]
    pub cooling: BTreeMap<KnobId, i32>,
    pub duration_s: u64,
    pub all_core: f64,
    pub single_core: f64,
}

/// The finished run on every core of a [`SpeedReference`] whose other run was
/// cut. It counts under the same conditions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HalfReference {
    pub boot: Option<String>,
    pub factory: BTreeMap<KnobId, i32>,
    pub cooling: BTreeMap<KnobId, i32>,
    pub duration_s: u64,
    pub all_core: f64,
}

/// A measurement of the reference: a candidate of the program's own with
/// every CPU knob at factory and no cooling one slower. It is no trial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceRun {
    pub candidate_id: String,
    /// It is not for a limit trial: only the core values are at factory, to
    /// see what the kept ones gain.
    #[serde(default)]
    pub gain: bool,
    pub applied_ms: u64,
    pub applied_boot: Option<String>,
    /// The newest event of the daemon before it was applied: what is told of
    /// a candidate up to there is about an earlier one.
    #[serde(default)]
    pub after_seq: u64,
    /// It is counted as failed already.
    #[serde(default)]
    pub failed: bool,
    /// The daemon's log showed its candidate to be off again.
    #[serde(default)]
    pub over: bool,
    /// It went off because the computer slept.
    #[serde(default)]
    pub slept: bool,
    /// It went off because the daemon stopped in an orderly way.
    #[serde(default)]
    pub stopped: bool,
    /// The log of hardware errors could not be read for it.
    #[serde(default)]
    pub unread: bool,
    /// The daemon was killed under it, and not the computer.
    #[serde(default)]
    pub killed: bool,
}

/// Why limit trials are stopped although no value of theirs failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedStop {
    /// The computer crashed twice at factory values, while the speed was
    /// measured.
    FactoryCrash,
    /// It failed twice at factory values, not by a crash each time.
    FactoryFailure,
    /// The speed could not be measured for two trials.
    Unmeasured,
}

/// How far an owed step back moves a kept value toward stability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepBackTarget {
    /// One step toward stability (default for older saved sessions and core
    /// re-tests).
    #[default]
    OneStep,
    /// `min_margin_steps` steps toward stability (first unattributed limit
    /// trial failure).
    Margin,
    /// All the way to factory, or the nearest allowed safer value if factory
    /// is barred by a failure point (second unattributed limit trial failure).
    Factory,
}

/// A kept value that failed: it raised a machine check or computed wrongly,
/// or the computer crashed while it was under test. It is on record as failed
/// from the save that first holds this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwedStepBack {
    pub knob: KnobId,
    pub kept: i32,
    #[serde(default)]
    pub target: StepBackTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateCleanup {
    pub id: String,
    pub failure_note: Option<String>,
}

/// Changes under test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingTrial {
    pub changes: Vec<KnobChange>,
    /// Knobs to count as finished if the trial passes.
    pub done_after: Vec<KnobId>,
    /// Values from before the changes.
    pub base: BTreeMap<KnobId, i32>,
    pub interruptions: u32,
    /// When the changes were last put on the hardware, as long as that
    /// attempt has not been judged. The log from then on still speaks about
    /// them.
    #[serde(default)]
    pub applied_ms: Option<u64>,
    /// The boot of `applied_ms`, where it can be told.
    #[serde(default)]
    pub applied_boot: Option<String>,
    /// Daemon-issued identity of the candidate created for this attempt.
    #[serde(default)]
    pub candidate_id: Option<String>,
    /// The daemon has yet to acknowledge the apply request.
    #[serde(default)]
    pub apply_unconfirmed: bool,
    /// Curve Optimizer cores of a deferred trial that still lack evidence.
    /// `None` means every tuned CO core (older stores, or where per-core use
    /// could not be told); `Some(vec![])` means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lacking_cores: Option<Vec<u32>>,
    /// Whether a deferred trial still owes whole-computer use (for non-CO
    /// knobs, or when per-core use could not be told). `None` derives it from
    /// whether the trial has non-CO knobs or no lacking CO cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lacking_whole: Option<bool>,
    /// Whether this pending trial is an idle test running verified loads on
    /// lacking cores while the user is away.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub idle_test: bool,
    /// Whether this trial changes a CPU limit knob without being a boost raise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limit_trial: bool,
    /// Kept CO values off factory and boost values kept above factory, stored
    /// before applying a limit trial so blame does not depend on what the
    /// daemon offers afterwards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limit_kept: Vec<KnobChange>,
    /// Factory values of the knobs in `changes`, stored before applying a
    /// limit trial.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limit_factory: BTreeMap<KnobId, i32>,
    /// The performance loss in percent that the decision said it accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_slowdown_pct: Option<u32>,
    /// The runs of this attempt include the test of every kept
    /// curve-optimizer value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retests_co: bool,
    /// How many attempts of this limit trial could not be carried out. They
    /// are its own: no other trial's verdict says anything about them.
    #[serde(default)]
    pub broken_attempts: u32,
    /// What kept this limit trial from being run, and what follows from it.
    #[serde(default)]
    pub not_run: NotRun,
    /// What the runs of this trial have shown so far, where they count over the
    /// user's returns.
    #[serde(default)]
    pub progress: Progress,
    /// The last returns of the user that cut it, in the same trials.
    #[serde(default)]
    pub returns: Returns,
    /// The last attempt of this limit trial, as long as the daemon's log has
    /// not shown it to be over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<LimitAttempt>,
}

/// An attempt of a limit trial whose values may still be on the hardware: what
/// goes wrong with them is its doing, also where the trial waits again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitAttempt {
    /// The daemon's event cursor before the apply.
    pub after: u64,
    #[serde(default)]
    pub candidate_id: Option<String>,
    /// [`PendingTrial::limit_kept`] of the attempt.
    #[serde(default)]
    pub kept: Vec<KnobChange>,
    /// [`PendingTrial::limit_factory`] of the attempt.
    #[serde(default)]
    pub factory: BTreeMap<KnobId, i32>,
}

impl LimitAttempt {
    /// Whether `event` can be about this attempt: it is newer than the apply
    /// and names no other candidate.
    pub(crate) fn may_have_logged(&self, event: &Event) -> bool {
        let other = event.candidate_id.is_some()
            && self.candidate_id.is_some()
            && event.candidate_id != self.candidate_id;
        event.seq > self.after && !other
    }
}

impl PendingTrial {
    /// Whether it was tried before and a return of the user cut it, where its
    /// runs count over the returns.
    pub(crate) fn was_cut(&self) -> bool {
        self.returns.needs_ms > 0 || self.progress.finished_runs() > 0
    }

    /// The attempt is over: its values go off the hardware. When they were on
    /// is kept for a limit trial, for errors that show in the log later.
    pub(crate) fn end_attempt(&mut self, last_check_ms: u64) {
        if let Some(from_ms) = self.applied_ms.take()
            && self.limit_trial
        {
            let on = &mut self.progress.on_hardware;
            // The log is not read that far back again.
            on.retain(|time| time.may_show_after(last_check_ms));
            on.push(TimeOn {
                boot: self.applied_boot.take(),
                from_ms,
                to_ms: None,
            });
        }
        self.applied_boot = None;
    }
}

/// Trials in a row that ended without having been carried out. Those of the
/// slot count their own attempts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Untried {
    pub in_a_row: u32,
    /// What kept the last one from it.
    pub why: Option<NotRunReason>,
    /// What the model was asked at once over.
    pub told: Vec<NotRunReason>,
}

/// Returns of the user in a row that each cut the same run of a trial, or of
/// the measurement it needs, with no run finished since.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Returns {
    pub in_a_row: u32,
    /// The longest time any of these goes had until the user was back.
    pub longest_ms: u64,
    /// The undisturbed time that the run cut last needs.
    pub needs_ms: u64,
    /// That run is one of the program's own: no plan makes it shorter.
    pub own: bool,
    /// The model has yet to be told.
    pub tell: bool,
}

/// Returns in a row that show that a run fits no pause of the user.
pub(crate) const MAX_RETURNS: u32 = 3;

impl Returns {
    /// Whether the run cut last fitted none of the last pauses.
    pub(crate) fn fits_none(&self) -> bool {
        self.in_a_row >= MAX_RETURNS
    }

    pub(crate) fn needed_minutes(&self) -> u32 {
        u32::try_from(self.needs_ms.div_ceil(60_000)).unwrap_or(u32::MAX)
    }

    pub(crate) fn longest_minutes(&self) -> u32 {
        u32::try_from(self.longest_ms / 60_000).unwrap_or(u32::MAX)
    }
}

/// When the values of an attempt were on the hardware. Without an end they
/// still are, as far as is known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeOn {
    /// The boot they were applied in: they were off in every later one.
    pub boot: Option<String>,
    pub from_ms: u64,
    pub to_ms: Option<u64>,
}

/// How long after it was raised a corrected error may show in the log: the
/// kernel looks for them at this interval (`check_interval` of the machine
/// check code, `INITIAL_CHECK_INTERVAL` in Linux 7.4).
pub(crate) const CHECK_INTERVAL_MS: u64 = 5 * 60 * 1000;

impl TimeOn {
    /// Whether an error that shows in the log at `at_ms` of the present `boot`
    /// may have been raised in this time. A boot that cannot be told may be
    /// the same.
    pub(crate) fn covers(&self, at_ms: u64, boot: Option<&str>) -> bool {
        let then = self.boot.as_deref();
        let same = then.is_none() || boot.is_none() || then == boot;
        let shows = |to: u64| at_ms <= to.saturating_add(CHECK_INTERVAL_MS);
        same && self.from_ms <= at_ms && self.to_ms.is_none_or(shows)
    }

    /// Whether an error of this time may still show at or after `ms`.
    fn may_show_after(&self, ms: u64) -> bool {
        let shows = |to: u64| ms <= to.saturating_add(CHECK_INTERVAL_MS);
        self.to_ms.is_none_or(shows)
    }
}

/// A call to the model that was made and could not be stored. It is kept small,
/// as what refuses a large row may still take the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnsavedCall {
    pub provider: String,
    pub at_ms: u64,
    pub call: CallRecord,
}

impl UnsavedCall {
    pub(crate) fn new(provider: &str, call: CallRecord, at_ms: u64) -> Self {
        Self {
            provider: provider.to_owned(),
            at_ms,
            call: CallRecord {
                request: Vec::new(),
                response: call.response.map(|_| String::new()),
                ..call
            },
        }
    }
}

/// A curve-optimizer value that is not kept any more, or was not when it was
/// tried, and that an error may still be found of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriedCo {
    pub change: KnobChange,
    pub on: TimeOn,
    /// It was recorded as failed already.
    #[serde(default)]
    pub failed: bool,
}

/// What a trial has shown in the pauses of the user so far.
/// It speaks for the state it was made under and for no other.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    /// The finished runs of its phase, and those of the re-test it makes.
    pub done: FinishedRuns,
    /// The counted measuring runs, as long as they are not judged for good.
    pub readings: Option<TrialReadings>,
    /// What the trial was found to cost. It stands for the measuring runs,
    /// also after a clean restart.
    pub measured: Option<Measured>,
    /// The highest clock a single core reached in the finished runs.
    pub reached_mhz: Option<i32>,
    /// When the values were on the hardware in the attempts that were cut.
    pub on_hardware: Vec<TimeOn>,
}

impl Progress {
    /// How many finished runs count: those of the phase, and the measuring
    /// ones, which are two.
    pub(crate) fn finished_runs(&self) -> usize {
        let measured = match (&self.measured, &self.readings) {
            (Some(_), _) => 2,
            (None, Some(readings)) => {
                usize::from(readings.all_core.is_some())
                    + usize::from(readings.single_core.is_some())
            }
            (None, None) => 0,
        };
        self.done.runs.len() + measured
    }

    /// Nothing that was shown counts any more.
    pub(crate) fn void(&mut self) {
        *self = Self {
            on_hardware: std::mem::take(&mut self.on_hardware),
            ..Self::default()
        };
    }

    /// Whether an error that shows at `at_ms` of the present `boot` may have
    /// been raised while the values were on the hardware.
    pub(crate) fn was_on(&self, at_ms: u64, boot: Option<&str>) -> bool {
        self.on_hardware.iter().any(|on| on.covers(at_ms, boot))
    }

    /// Starts anew unless it was made in `boot`, which must be known, and with
    /// the values of `state`.
    pub(crate) fn hold_to(&mut self, boot: Option<&str>, state: &KnobValues) {
        if !self.done.hold_to(boot, state) {
            let done = std::mem::take(&mut self.done);
            self.void();
            self.done = done;
        }
    }
}

/// The factory and the kept value of every knob offered at a time.
pub type KnobValues = BTreeMap<KnobId, (i32, i32)>;

/// Whether two readings show the same values. A GPU knob that one of them does
/// not have is passed over: its driver comes and goes, and no test run loads
/// the GPU.
fn same_values(one: &KnobValues, other: &KnobValues) -> bool {
    let within = |a: &KnobValues, b: &KnobValues| {
        a.iter().all(|(id, value)| match b.get(id) {
            Some(other) => other == value,
            None => id.as_str().starts_with("gpu."),
        })
    };
    within(one, other) && within(other, one)
}

/// Test runs that came to their end without an error, and the state of the
/// computer that they were made in.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FinishedRuns {
    /// The boot the daemon was last heard in with nothing against them.
    pub boot: Option<String>,
    pub state: KnobValues,
    pub runs: Vec<FinishedRun>,
}

impl FinishedRuns {
    /// Whether the runs count in `boot` with the values of `state`. A boot that
    /// cannot be told may be any other.
    pub(crate) fn holds_for(&self, boot: Option<&str>, state: &KnobValues) -> bool {
        boot.is_some() && self.boot.as_deref() == boot && same_values(&self.state, state)
    }

    /// Keeps the runs if they hold for `boot` and `state`, and starts anew if
    /// not. A knob that is away now is held to its last value once it is back.
    /// `true` if they were kept.
    pub(crate) fn hold_to(&mut self, boot: Option<&str>, state: &KnobValues) -> bool {
        let holds = self.holds_for(boot, state);
        if holds {
            self.state.extend(state.clone());
        } else {
            *self = Self {
                boot: boot.map(str::to_owned),
                state: state.clone(),
                runs: Vec::new(),
            };
        }
        holds
    }

    pub(crate) fn add(&mut self, run: &BenchRun, iterations_per_s: f64) {
        self.runs.push(FinishedRun {
            kind: run.kind,
            cpu: run.cpu,
            period_ms: run.period_ms,
            duration_ms: millis(run.duration),
            // What is not a number could not be read back.
            iterations_per_s: match iterations_per_s.is_finite() {
                true => iterations_per_s,
                false => 0.0,
            },
        });
    }

    /// Those of `runs` that are still to be made: each finished one stands for
    /// one identical run.
    pub(crate) fn left_of<T>(&self, runs: Vec<T>, run_of: impl Fn(&T) -> &BenchRun) -> Vec<T> {
        let mut finished: Vec<&FinishedRun> = self.runs.iter().collect();
        runs.into_iter()
            .filter(|run| {
                let at = finished.iter().position(|done| done.is(run_of(run)));
                at.map(|at| finished.swap_remove(at)).is_none()
            })
            .collect()
    }
}

/// How long a test of the kept values that something ended waits before it is
/// tried again: at first, and doubled so many times at most while it is always
/// the same that ends it.
const RETEST_HOLD_MS: u64 = 24 * 60 * 60 * 1000;
const RETEST_HOLD_DOUBLINGS: u32 = 2;

/// What ended a test of the kept values without one of them to blame. The same
/// on another physical core, or on one that is not named, is another trouble.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetestTrouble {
    Logged {
        kind: KernelErrorKind,
        core: Option<usize>,
    },
    ComputeMismatch {
        core: Option<usize>,
    },
    LoadCrashed {
        core: Option<usize>,
    },
    Overheated,
}

/// What holds the due test of the kept values back: an error nobody can be
/// blamed for, a report of the daemon, or loads that cannot be run ended it
/// with runs left. It is not done, and trying it again at once would find the
/// same.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetestHold {
    /// When it ended last.
    pub since_ms: Option<u64>,
    /// The model was told that it cannot be run.
    pub told: bool,
    /// The values that were kept then.
    pub state: KnobValues,
    /// What ended it with them so far. Each is news to the model once.
    pub known: Vec<RetestTrouble>,
    /// How many times in a row nothing new ended it.
    pub repeats: u32,
    /// The loads that could not be run when they were last tried, by kind and
    /// logical CPU, in the order they were tried.
    pub failed_loads: Vec<(PatternKind, Option<u32>)>,
    /// Those that worked again after the model was told: that one of them
    /// cannot be run is news once more.
    pub mended_loads: Vec<(PatternKind, Option<u32>)>,
    /// How many of its loads in a row ended with the program, or with the
    /// daemon alone, while the computer went on.
    pub deaths: u32,
    /// The most runs of it that were finished at a time: only one more than
    /// that is progress, and not one that is made anew.
    pub furthest: usize,
}

/// How many tries of a load in a row may end with the program or the daemon
/// before it is held.
pub(crate) const MAX_LOAD_DEATHS: u32 = 3;

impl RetestHold {
    /// The test is due anew and waits no more, unless its loads end the
    /// program: a daemon may ask for the test at each of its starts.
    fn make_due(&mut self) {
        if self.deaths < MAX_LOAD_DEATHS {
            *self = Self {
                deaths: self.deaths,
                furthest: self.furthest,
                ..Self::default()
            };
        }
    }

    /// Notes that `finished` runs of the test are stored now.
    pub(crate) fn note_finished(&mut self, finished: usize) {
        if finished > self.furthest {
            self.furthest = finished;
            self.deaths = 0;
        }
    }

    /// Whether the test waits at `now_ms`. A clock that was set back does not
    /// make it wait longer.
    pub(crate) fn holds(&self, now_ms: u64) -> bool {
        self.since_ms
            .and_then(|since| now_ms.checked_sub(since))
            .is_some_and(|waited| {
                waited < RETEST_HOLD_MS << self.repeats.min(RETEST_HOLD_DOUBLINGS)
            })
    }

    /// Forgets what the model was told if other values are kept now. A session
    /// of the previous version does not say which they were.
    pub(crate) fn hold_to(&mut self, state: &KnobValues) {
        if self.state.is_empty() || same_values(&self.state, state) {
            self.state.extend(state.clone());
        } else {
            *self = Self {
                since_ms: self.since_ms,
                deaths: self.deaths,
                furthest: self.furthest,
                failed_loads: std::mem::take(&mut self.failed_loads),
                state: state.clone(),
                ..Self::default()
            };
        }
    }

    /// Notes what ended the test. `true` if that is news to the model.
    pub(crate) fn note(&mut self, troubles: &[RetestTrouble]) -> bool {
        let before = self.known.len();
        for trouble in troubles {
            if !self.known.contains(trouble) {
                self.known.push(trouble.clone());
            }
        }
        let news = troubles.is_empty() || self.known.len() > before;
        self.repeats = match news {
            true => 0,
            false => self.repeats.saturating_add(1),
        };
        news
    }

    /// Notes that the test cannot be run. `true` if that is news to the model.
    pub(crate) fn note_not_run(&mut self) -> bool {
        let failed = &self.failed_loads;
        let before = self.mended_loads.len();
        self.mended_loads.retain(|load| !failed.contains(load));
        let again = self.mended_loads.len() < before;
        !std::mem::replace(&mut self.told, true) || again
    }

    /// Puts a load that cannot be run behind all others.
    pub(crate) fn load_failed(&mut self, kind: PatternKind, cpu: Option<u32>) {
        let load = (kind, cpu);
        self.failed_loads.retain(|failed| *failed != load);
        self.failed_loads.push(load);
    }

    pub(crate) fn load_works(&mut self, run: &BenchRun) {
        let load = (run.kind, run.cpu);
        if let Some(at) = self.failed_loads.iter().position(|failed| *failed == load) {
            self.failed_loads.remove(at);
            if self.told && !self.mended_loads.contains(&load) {
                self.mended_loads.push(load);
            }
        }
    }

    /// The place of `run` among the loads to be made: those that failed last
    /// go last, so that they do not keep the others from being made.
    pub(crate) fn place_of(&self, run: &BenchRun) -> usize {
        let failed = |load: &(PatternKind, Option<u32>)| *load == (run.kind, run.cpu);
        self.failed_loads
            .iter()
            .position(failed)
            .map_or(0, |at| at + 1)
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// One finished run under a load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FinishedRun {
    pub kind: PatternKind,
    pub cpu: Option<u32>,
    pub period_ms: Option<u64>,
    pub duration_ms: u64,
    pub iterations_per_s: f64,
}

impl FinishedRun {
    fn is(&self, run: &BenchRun) -> bool {
        self.kind == run.kind
            && self.cpu == run.cpu
            && self.period_ms == run.period_ms
            && self.duration_ms == millis(run.duration)
    }
}

/// The counted measuring runs under a limit trial. Raw speeds, so they are
/// only compared with the reference they were made for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrialReadings {
    pub reference: SpeedReference,
    pub all_core: Option<AllCoreReading>,
    pub single_core: Option<f64>,
}

/// The counted run on every core, with what is shown of it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AllCoreReading {
    pub iterations_per_s: f64,
    pub package_w: Option<i32>,
    pub max_temp_c: Option<i32>,
}

/// That a waiting limit trial could not be run. The model is told `why` in
/// every consultation while it is so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotRun {
    /// What kept its last attempt from being carried out; `None` while the
    /// trial only waits for the computer to be idle.
    pub why: Option<NotRunReason>,
    /// Whether it is held over that: no question is asked at once any more.
    pub held: bool,
    /// The model answered a consultation that carried it while the trial was
    /// held. One is made for that per trial, so this stays when the trial is
    /// held again.
    pub told: bool,
}

impl NotRun {
    /// Whether a consultation is still to be made over this alone.
    pub(crate) fn asks_for_a_consultation(&self) -> bool {
        self.held && !self.told
    }
}

/// Curve Optimizer core index of `knob`, if it is `cpu.co.coreN`.
pub(crate) fn co_core_of(knob: &KnobId) -> Option<u32> {
    knob.as_str().strip_prefix("cpu.co.core")?.parse().ok()
}

/// Every tuned Curve Optimizer core of `changes`, in order, without duplicates.
pub(crate) fn co_cores_of(changes: &[KnobChange]) -> Vec<u32> {
    let mut out = Vec::new();
    for core in changes.iter().filter_map(|c| co_core_of(&c.knob)) {
        if !out.contains(&core) {
            out.push(core);
        }
    }
    out
}

/// Whether `changes` touches any knob other than Curve Optimizer.
pub(crate) fn has_non_co(changes: &[KnobChange]) -> bool {
    changes.iter().any(|c| co_core_of(&c.knob).is_none())
}

/// Curve Optimizer cores of `changes` restricted to `lacking` when `Some`.
pub(crate) fn lacking_cores_of(changes: &[KnobChange], lacking: Option<&[u32]>) -> Vec<u32> {
    let all = co_cores_of(changes);
    match lacking {
        None => all,
        Some(list) => all.into_iter().filter(|c| list.contains(c)).collect(),
    }
}

/// Whether a trial with `changes` still owes whole-computer use.
pub(crate) fn lacking_whole_for(
    changes: &[KnobChange],
    lacking_cores: Option<&[u32]>,
    lacking_whole: Option<bool>,
) -> bool {
    lacking_whole.unwrap_or_else(|| {
        has_non_co(changes) || lacking_cores_of(changes, lacking_cores).is_empty()
    })
}

/// Curve Optimizer cores of `trial` that still lack evidence.
pub(crate) fn lacking_of(trial: &PendingTrial) -> Vec<u32> {
    lacking_cores_of(&trial.changes, trial.lacking_cores.as_deref())
}

/// Whether `trial` still owes whole-computer use.
pub(crate) fn lacking_whole_of(trial: &PendingTrial) -> bool {
    lacking_whole_for(
        &trial.changes,
        trial.lacking_cores.as_deref(),
        trial.lacking_whole,
    )
}

/// How long to wait for another program that writes to the file.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The history database.
#[derive(Debug)]
pub struct HistoryStore {
    conn: Connection,
}

impl HistoryStore {
    /// Opens the database at `path`, creating it if needed. Its directory
    /// must exist.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        // Made private before SQLite makes it: its journal files take the
        // mode of the database.
        let private = || -> std::io::Result<()> {
            std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .mode(FILE_MODE)
                .open(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(FILE_MODE))
        };
        private().map_err(|source| StoreError::Directory {
            path: path.to_path_buf(),
            source,
        })?;
        Self::prepare(Connection::open(path)?)
    }

    /// Opens the history kept in `data_dir`, creating the directory first.
    pub fn open_in(data_dir: &Path) -> Result<Self, StoreError> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(DIRECTORY_MODE)
            .create(data_dir)
            .map_err(|source| StoreError::Directory {
                path: data_dir.to_path_buf(),
                source,
            })?;
        Self::open(&data_dir.join(HISTORY_FILE))
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::prepare(Connection::open_in_memory()?)
    }

    /// Creates the tables of a new database, carries an older one over and
    /// refuses an unknown one.
    ///
    /// One transaction that writes from its beginning: of two programs that
    /// open the file at once, the second waits and then finds the work done.
    fn prepare(mut conn: Connection) -> Result<Self, StoreError> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // Also syncs the directory after the journal is deleted: without that
        // a power loss may bring the journal back and undo the last commit,
        // which is the mark of the load that froze the computer.
        conn.pragma_update(None, "synchronous", "EXTRA")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match tx.query_row("PRAGMA user_version", [], |row| row.get(0))? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.execute_batch(QUALIFICATIONS)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            FIRST_VERSION => {
                carry_over_from_first(&tx)?;
                add_measurements(&tx)?;
                add_loads(&tx)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            UNMEASURED_VERSION => {
                add_measurements(&tx)?;
                add_loads(&tx)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            LOADLESS_VERSION => {
                add_loads(&tx)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {}
            other => return Err(StoreError::Version(other)),
        }
        note_exam_rules(&tx)?;
        note_workload_version(&tx)?;
        tx.commit()?;
        Ok(Self { conn })
    }

    /// Notes the verdict of an exam of `model` of `provider`, which was given
    /// with the rules of `real_hardware` or with those of the simulator.
    pub fn record_qualification(
        &self,
        provider: &str,
        model: &str,
        passed: bool,
        real_hardware: bool,
        summary: &str,
        at_ms: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO qualifications (at_ms, provider, model, passed, summary, real_hardware)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                db_ms(at_ms),
                provider,
                model,
                passed,
                summary,
                real_hardware
            ],
        )?;
        Ok(())
    }

    /// The latest verdict of `model` of `provider` and the row it was written
    /// in. A pass under the rules of the simulator is none where the model is
    /// to work on `real_hardware`: it has not seen the rules there.
    pub fn latest_verdict(
        &self,
        provider: &str,
        model: &str,
        real_hardware: bool,
    ) -> Result<(Option<i64>, Verdict), StoreError> {
        let latest = self
            .conn
            .query_row(
                "SELECT id, passed, real_hardware FROM qualifications
                 WHERE provider = ?1 AND model = ?2 ORDER BY id DESC LIMIT 1",
                params![provider, model],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        Ok(match latest {
            None => (None, Verdict::Unexamined),
            Some((row, false, _)) => (Some(row), Verdict::Failed),
            Some((row, true, false)) if real_hardware => (Some(row), Verdict::Unexamined),
            Some((row, true, _)) => (Some(row), Verdict::Passed),
        })
    }

    /// What the latest exam of `model` of `provider` found.
    pub fn verdict(&self, provider: &str, model: &str) -> Result<Verdict, StoreError> {
        Ok(self.latest_verdict(provider, model, false)?.1)
    }

    /// Whether the latest exam of `model` of `provider` was passed.
    pub fn is_qualified(&self, provider: &str, model: &str) -> Result<bool, StoreError> {
        Ok(self.verdict(provider, model)? == Verdict::Passed)
    }

    /// Every exam verdict, oldest written first.
    pub fn qualifications(&self) -> Result<Vec<Qualification>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT at_ms, provider, model, passed, summary FROM qualifications
             ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Qualification {
                at_ms: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                provider: row.get(1)?,
                model: row.get(2)?,
                passed: row.get(3)?,
                summary: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn record_call(
        &self,
        provider: &str,
        call: &CallRecord,
        at_ms: u64,
    ) -> Result<(), StoreError> {
        let (ok, text) = match &call.response {
            Ok(text) => (true, text),
            Err(error) => (false, error),
        };
        let failure = call.failure.map(failure_name).transpose()?;
        let status = match call.failure {
            Some(CallFailure::Http { status }) => Some(status),
            _ => None,
        };
        self.conn.execute(
            "INSERT INTO llm_calls (at_ms, provider, model, purpose, prompt_tokens,
                 completion_tokens, cost_usd, request_json, response_text, ok,
                 failure, http_status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                db_ms(at_ms),
                provider,
                call.model,
                wire_name(&call.purpose)?,
                call.usage.map(|usage| usage.prompt_tokens),
                call.usage.map(|usage| usage.completion_tokens),
                call.usage.and_then(|usage| usage.cost_usd),
                serde_json::to_string(&call.request)?,
                text,
                ok,
                failure,
                status,
            ],
        )?;
        Ok(())
    }

    /// How each recorded call failed, oldest first.
    pub fn call_failures(&self) -> Result<Vec<Option<CallFailure>>, StoreError> {
        let mut statement = self
            .conn
            .prepare("SELECT failure, http_status FROM llm_calls ORDER BY at_ms, id")?;
        let mut rows = statement.query([])?;
        let mut failures = Vec::new();
        while let Some(row) = rows.next()? {
            let kind: Option<String> = row.get(0)?;
            let status: Option<u16> = row.get(1)?;
            failures.push(
                kind.map(|kind| {
                    serde_json::from_value(serde_json::json!({"kind": kind, "status": status}))
                })
                .transpose()?,
            );
        }
        Ok(failures)
    }

    /// The cost of the UTC calendar month that holds `at_ms`. A call that
    /// never reached the provider does not count as one of unknown price.
    pub fn month_cost(&self, at_ms: u64) -> Result<MonthCost, StoreError> {
        let (start, end) = self.period(at_ms, "start of month", "+1 month")?;
        let cost = self.conn.query_row(
            "SELECT TOTAL(cost_usd),
                    COUNT(*) FILTER (WHERE cost_usd IS NULL AND failure IS NOT 'unreachable')
             FROM llm_calls WHERE at_ms >= ?1 AND at_ms < ?2",
            [start, end],
            |row| {
                Ok(MonthCost {
                    usd: row.get(0)?,
                    unknown_calls: row.get(1)?,
                })
            },
        )?;
        Ok(cost)
    }

    /// The number of calls the provider answered, with an answer or an error,
    /// on the UTC day that holds `at_ms`.
    pub fn calls_on_day(&self, at_ms: u64) -> Result<u32, StoreError> {
        let (start, end) = self.period(at_ms, "start of day", "+1 day")?;
        let calls = self.conn.query_row(
            "SELECT COUNT(*) FROM llm_calls
             WHERE at_ms >= ?1 AND at_ms < ?2 AND failure IS NOT 'unreachable'",
            [start, end],
            |row| row.get(0),
        )?;
        Ok(calls)
    }

    /// The bounds in milliseconds, end excluded, of the UTC period holding
    /// `at_ms`, given as SQLite date modifiers.
    fn period(&self, at_ms: u64, start: &str, length: &str) -> Result<(i64, i64), StoreError> {
        let bounds = self.conn.query_row(
            "SELECT unixepoch(?1, 'unixepoch', ?2) * 1000,
                    unixepoch(?1, 'unixepoch', ?2, ?3) * 1000",
            params![db_ms(at_ms) / 1000, start, length],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(bounds)
    }

    pub fn save_plan(&self, plan: &Plan, at_ms: u64) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO plans (at_ms, goal, json) VALUES (?1, ?2, ?3)",
            params![
                db_ms(at_ms),
                wire_name(&plan.goal)?,
                serde_json::to_string(plan)?
            ],
        )?;
        Ok(())
    }

    pub fn save_decision(
        &self,
        decision: &Decision,
        review: &DecisionReview,
        at_ms: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO decisions (at_ms, json, review_json) VALUES (?1, ?2, ?3)",
            params![
                db_ms(at_ms),
                serde_json::to_string(decision)?,
                serde_json::to_string(review)?
            ],
        )?;
        Ok(())
    }

    pub fn record_trial(&self, trial: &TrialRecord) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO trials (at_ms, goal, knob, value, outcome, measured, loads,
                 workload_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                db_ms(trial.at_unix_ms),
                wire_name(&trial.goal)?,
                trial.knob.as_str(),
                trial.value,
                wire_name(&trial.outcome)?,
                trial
                    .measured
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                trial
                    .loads
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                WORKLOAD_VERSION,
            ],
        )?;
        Ok(())
    }

    /// All trials that count beside the loads of now, oldest first. What a value
    /// lost under loads of another version says nothing of these: one that was
    /// too slow is as if it had not been tried, and a pass is without figures.
    /// Having passed those loads is not on record either, being no proof of
    /// what these would find. A pass without any load of the program stays one.
    pub fn trials(&self) -> Result<Vec<TrialRecord>, StoreError> {
        let stored = self.stored_trials()?.into_iter();
        Ok(stored.filter_map(StoredTrial::of_now).collect())
    }

    /// All trials as they were stored, oldest first.
    pub(crate) fn stored_trials(&self) -> Result<Vec<StoredTrial>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT at_ms, goal, knob, value, outcome, measured, loads,
                 workload_version FROM trials
             ORDER BY at_ms, id",
        )?;
        let mut rows = statement.query([])?;
        let mut trials = Vec::new();
        while let Some(row) = rows.next()? {
            let mut trial = TrialRecord {
                at_unix_ms: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                goal: from_wire_name(row.get(1)?)?,
                knob: from_wire_name(row.get(2)?)?,
                value: row.get(3)?,
                outcome: from_wire_name(row.get(4)?)?,
                measured: row
                    .get::<_, Option<String>>(5)?
                    .map(|json| serde_json::from_str::<Measured>(&json))
                    .transpose()?,
                loads: row
                    .get::<_, Option<String>>(6)?
                    .map(|json| serde_json::from_str(&json))
                    .transpose()?,
            };
            // An earlier version did not round the loss up.
            if trial.outcome == TrialOutcome::TooSlow
                && let Some(measured) = &mut trial.measured
            {
                let over = i32::try_from(measured.accepted_pct).map_or(i32::MAX, |pct| pct + 1);
                measured.slowdown_pct = measured.slowdown_pct.max(over);
            }
            trials.push(StoredTrial {
                trial,
                other_loads: row.get::<_, u32>(7)? != WORKLOAD_VERSION,
            });
        }
        Ok(trials)
    }

    /// The trials to show of each knob value, newest first, at most `limit`
    /// rows. Which of a value's rows are shown, one or two, is said at
    /// [`rows_to_show`].
    ///
    /// A measurement holds under the factory values it was taken with: where
    /// `factory` has others, a value that was too slow then is as if it had
    /// not been tried, and a pass is shown without its figures.
    pub fn history_for_prompt(
        &self,
        limit: usize,
        factory: &BTreeMap<KnobId, i32>,
    ) -> Result<Vec<TrialRecord>, StoreError> {
        let mut trials = self.trials()?;
        trials.retain_mut(|trial| {
            let stale = trial.measured.take_if(|m| !m.is_valid_for(factory));
            stale.is_none() || trial.outcome != TrialOutcome::TooSlow
        });
        // The position in `trials` orders the rows in time.
        let mut values: BTreeMap<(&KnobId, i32), Vec<usize>> = BTreeMap::new();
        for (position, trial) in trials.iter().enumerate() {
            values
                .entry((&trial.knob, trial.value))
                .or_default()
                .push(position);
        }
        let mut groups: Vec<Vec<usize>> = values
            .into_values()
            .map(|positions| {
                let rows: Vec<_> = positions.iter().map(|&at| &trials[at]).collect();
                rows_to_show(&rows)
                    .into_iter()
                    .map(|at| positions[at])
                    .collect()
            })
            .collect();
        // The rows of one value stay together: one of them alone would say
        // something else.
        groups.sort_by_key(|group| Reverse(group.iter().max().copied()));
        let mut shown = Vec::new();
        for group in groups {
            if shown.len() + group.len() > limit {
                break;
            }
            shown.extend(group);
        }
        shown.sort_by_key(|&position| Reverse(position));
        Ok(shown
            .into_iter()
            .map(|at| {
                let mut row = trials[at].clone();
                row.measured = row.measured.map(Measured::brief);
                row
            })
            .collect())
    }

    /// The values at which each knob failed, in ascending order.
    pub fn failure_points(&self) -> Result<BTreeMap<KnobId, Vec<i32>>, StoreError> {
        let mut points: BTreeMap<KnobId, BTreeSet<i32>> = BTreeMap::new();
        for trial in self.trials()? {
            if is_failure(trial.outcome) {
                points.entry(trial.knob).or_default().insert(trial.value);
            }
        }
        Ok(points
            .into_iter()
            .map(|(knob, values)| (knob, values.into_iter().collect()))
            .collect())
    }

    pub fn record_window(&self, window: &WindowSummary, at_ms: u64) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO windows (at_ms, phase_id, json, workload_version)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                db_ms(at_ms),
                window.phase_id,
                serde_json::to_string(window)?,
                WORKLOAD_VERSION
            ],
        )?;
        Ok(())
    }

    /// Adds `errors` to the newest window if that is of phase `phase_id`: they
    /// were logged after its load.
    pub fn add_to_last_window(
        &self,
        phase_id: &str,
        errors: &[KernelErrorBrief],
    ) -> Result<(), StoreError> {
        let mut statement = self
            .conn
            .prepare("SELECT id, phase_id, json FROM windows ORDER BY id DESC LIMIT 1")?;
        let mut rows = statement.query([])?;
        let Some(row) = rows.next()? else {
            return Ok(());
        };
        if row.get::<_, String>(1)? != phase_id {
            return Ok(());
        }
        let mut window: WindowSummary = serde_json::from_str(&row.get::<_, String>(2)?)?;
        window.kernel_errors.extend_from_slice(errors);
        self.conn.execute(
            "UPDATE windows SET json = ?1 WHERE id = ?2",
            params![serde_json::to_string(&window)?, row.get::<_, i64>(0)?],
        )?;
        Ok(())
    }

    /// The newest `limit` windows recorded at or after `at_ms`, oldest first.
    /// The runs of loads of another version are none of them: their speeds
    /// would be compared with those of now.
    pub fn windows_since(
        &self,
        at_ms: u64,
        limit: usize,
    ) -> Result<Vec<WindowSummary>, StoreError> {
        // SQLite reads a negative limit as no limit.
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut statement = self.conn.prepare(
            "SELECT json FROM
                 (SELECT id, at_ms, json FROM windows WHERE at_ms >= ?1
                      AND (workload_version = ?3 OR NOT json_extract(json, '$.load'))
                  ORDER BY at_ms DESC, id DESC LIMIT ?2)
             ORDER BY at_ms, id",
        )?;
        let mut rows = statement.query(params![db_ms(at_ms), limit, WORKLOAD_VERSION])?;
        let mut windows = Vec::new();
        while let Some(row) = rows.next()? {
            windows.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
        }
        Ok(windows)
    }

    pub fn save_baseline(
        &self,
        at_factory: bool,
        windows: &[WindowSummary],
        at_ms: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO baseline (at_ms, at_factory, json, workload_version)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                db_ms(at_ms),
                at_factory,
                serde_json::to_string(windows)?,
                WORKLOAD_VERSION
            ],
        )?;
        Ok(())
    }

    /// The newest baseline: whether it was taken at factory settings, and its
    /// windows. One made with loads of another version is none.
    pub fn load_baseline(&self) -> Result<Option<(bool, Vec<WindowSummary>)>, StoreError> {
        let row: Option<(bool, String)> = self
            .conn
            .query_row(
                "SELECT at_factory, json FROM baseline WHERE workload_version = ?1
                 ORDER BY id DESC LIMIT 1",
                [WORKLOAD_VERSION],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(at_factory, json)| Ok((at_factory, serde_json::from_str(&json)?)))
            .transpose()
    }

    pub fn save_session(&self, session: &Session) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO session (key, json) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET json = excluded.json",
            params![SESSION_KEY, serde_json::to_string(session)?],
        )?;
        Ok(())
    }

    pub(crate) fn save_progress(
        &self,
        session: &Session,
        trials: &[TrialRecord],
    ) -> Result<(), StoreError> {
        if trials.is_empty() {
            return self.save_session(session);
        }
        let transaction = self.conn.unchecked_transaction()?;
        for trial in trials {
            self.record_trial(trial)?;
        }
        self.save_session(session)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn load_session(&self) -> Result<Option<Session>, StoreError> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT json FROM session WHERE key = ?1",
                [SESSION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let session: Option<Session> = json.map(|json| serde_json::from_str(&json)).transpose()?;
        Ok(session.map(|mut session| {
            session.adopt_attempt();
            session.hold_to_workload();
            session
        }))
    }
}

/// What version 2 added to the tables of version 1. A version 1 database made
/// before failed calls were stored with their kind lacks two columns of
/// `llm_calls` as well.
fn carry_over_from_first(conn: &Connection) -> Result<(), StoreError> {
    for (column, definition) in [("failure", "TEXT"), ("http_status", "INTEGER")] {
        let present: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('llm_calls') WHERE name = ?1",
            [column],
            |row| row.get(0),
        )?;
        if present == 0 {
            conn.execute_batch(&format!(
                "ALTER TABLE llm_calls ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    conn.execute_batch(QUALIFICATIONS)?;
    Ok(())
}

fn is_failure(outcome: TrialOutcome) -> bool {
    matches!(
        outcome,
        TrialOutcome::Mce
            | TrialOutcome::NvidiaXid
            | TrialOutcome::ComputeMismatch
            | TrialOutcome::LoadCrashed
            | TrialOutcome::Crashed
            | TrialOutcome::Overheated
    )
}

/// Which of `rows`, all of one knob value and oldest first, the model is
/// shown, as positions in `rows`.
///
/// A failure is shown by the newest one, and with it the newest measured
/// result (a row with a measurement, or `too_slow`) if there is one. Of a
/// limit knob, a crash that a later pass outlived is no failure here.
/// Without a failure the measured result is shown, with a `thermal` or
/// `stepped_back` row beside it if one is newer. With neither, the newest
/// row is shown, but rows without evidence do not hide a `thermal` or
/// `stepped_back` row, or a pass that outlived one of these or a crash.
fn rows_to_show(rows: &[&TrialRecord]) -> Vec<usize> {
    use TrialOutcome::*;
    let Some(newest) = rows.len().checked_sub(1) else {
        return Vec::new();
    };
    let limit = is_ceiling(&rows[newest].knob);
    let last_pass = rows.iter().rposition(|row| row.outcome == Passed);
    let outlived =
        |at: usize| limit && rows[at].outcome == Crashed && last_pass.is_some_and(|pass| pass > at);
    let newest_where = |wanted: &dyn Fn(usize, &TrialRecord) -> bool| {
        (0..rows.len()).rev().find(|&at| wanted(at, rows[at]))
    };
    let failure = newest_where(&|at, row| is_failure(row.outcome) && !outlived(at));
    let measured = newest_where(&|_, row| {
        !is_failure(row.outcome) && (row.measured.is_some() || row.outcome == TooSlow)
    });
    match (failure, measured) {
        (Some(failure), measured) => once(failure).chain(measured).collect(),
        (None, Some(measured)) => {
            let hot = newest_where(&|at, row| {
                at > measured && matches!(row.outcome, Thermal | SteppedBack)
            });
            once(measured).chain(hot).collect()
        }
        (None, None) => {
            let evidence =
                newest_where(&|_, row| !matches!(row.outcome, Untested | Interrupted | Rejected));
            let lasting = evidence.filter(|&at| match rows[at].outcome {
                Thermal | SteppedBack => true,
                Passed => rows[..at].iter().any(|row| match row.outcome {
                    Thermal | SteppedBack => true,
                    Crashed => limit,
                    _ => false,
                }),
                _ => false,
            });
            vec![lasting.unwrap_or(newest)]
        }
    }
}

/// What version 3 added to the tables of version 2.
fn add_measurements(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch("ALTER TABLE trials ADD COLUMN measured TEXT")?;
    Ok(())
}

/// What version 4 added to the tables of version 3.
fn add_loads(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch("ALTER TABLE trials ADD COLUMN loads TEXT")?;
    Ok(())
}

/// Exam verdicts were kept before the exam showed the rules of real hardware.
fn note_exam_rules(conn: &Connection) -> Result<(), StoreError> {
    let missing: bool = conn.query_row(
        "SELECT COUNT(*) > 0 AND SUM(name = 'real_hardware') = 0
         FROM pragma_table_info('qualifications')",
        [],
        |row| row.get(0),
    )?;
    if missing {
        conn.execute_batch(
            "ALTER TABLE qualifications ADD COLUMN real_hardware INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

/// What was measured and finished was kept before the loads had a version: it
/// is of the first one. The version of the database stays, or a program from
/// before that could not open it any more. Such a one does not know the column:
/// what it writes counts as of the first version, but it reads a baseline of
/// now as one of its own, and in the same boot the speed at factory too.
fn note_workload_version(conn: &Connection) -> Result<(), StoreError> {
    for table in ["trials", "windows", "baseline"] {
        let known: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = 'workload_version'",
            [table],
            |row| row.get(0),
        )?;
        if !known {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN workload_version INTEGER NOT NULL DEFAULT 1"
            ))?;
        }
    }
    Ok(())
}

/// A trial as it was stored.
pub(crate) struct StoredTrial {
    pub(crate) trial: TrialRecord,
    /// It was made with loads of another version than those of now.
    other_loads: bool,
}

impl StoredTrial {
    /// Whether the value passed loads of the program, but none that are those
    /// of now.
    pub(crate) fn passed_other_loads(&self) -> bool {
        let loads = self.trial.loads.as_ref();
        self.other_loads
            && loads.is_some_and(|l| !matches!(l, PassedLoads::Finished(all) if all.is_empty()))
    }

    /// What of it counts beside the loads of now.
    fn of_now(mut self) -> Option<TrialRecord> {
        if self.passed_other_loads() {
            self.trial.loads = None;
        }
        if self.other_loads {
            self.trial.measured = None;
        }
        let lost_speed_then = self.other_loads && self.trial.outcome == TrialOutcome::TooSlow;
        (!lost_speed_then).then_some(self.trial)
    }
}

/// SQLite integers are signed.
fn db_ms(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

/// The name a unit variant or an id has in JSON.
fn wire_name<T: Serialize>(value: &T) -> Result<String, StoreError> {
    Ok(serde_json::from_value(serde_json::to_value(value)?)?)
}

/// The `kind` a failed call has in JSON.
fn failure_name(failure: CallFailure) -> Result<String, StoreError> {
    let json = serde_json::to_value(failure)?;
    Ok(serde_json::from_value(json["kind"].clone())?)
}

fn from_wire_name<T: DeserializeOwned>(name: String) -> Result<T, StoreError> {
    Ok(serde_json::from_value(name.into())?)
}

#[cfg(test)]
mod tests {
    use aituner_ai::{ChatMessage, FinishedLoad, Purpose, Role, Usage};
    use aituner_schema::{DECISION_SCHEMA, MarkDone};

    use super::*;

    const NOV_1: u64 = 1_793_491_200_000;
    const NOV_30_NOON: u64 = 1_796_040_000_000;
    const DEC_1: u64 = 1_796_083_200_000;
    const DEC_8: u64 = 1_796_688_000_000;
    const DEC_8_NOON: u64 = 1_796_731_200_000;
    const DEC_9: u64 = 1_796_774_400_000;
    const JAN_1: u64 = 1_798_761_600_000;

    fn store() -> HistoryStore {
        HistoryStore::open_in_memory().unwrap()
    }

    fn knob(core: u32) -> KnobId {
        KnobId::try_from(format!("cpu.co.core{core}").as_str()).unwrap()
    }

    fn call(cost_usd: Option<f64>) -> CallRecord {
        CallRecord {
            purpose: Purpose::Decision,
            request: vec![ChatMessage {
                role: Role::User,
                content: "question".into(),
            }],
            response: Ok("answer".into()),
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 3,
                cost_usd,
            }),
            model: Some("m".into()),
            failure: None,
        }
    }

    fn trial(core: u32, value: i32, outcome: TrialOutcome, at: u64) -> TrialRecord {
        TrialRecord {
            goal: Goal::CoolPerformance,
            knob: knob(core),
            value,
            outcome,
            at_unix_ms: at,
            measured: None,
            loads: None,
        }
    }

    fn window(phase_id: &str) -> WindowSummary {
        serde_json::from_value(serde_json::json!({
            "phase_id": phase_id,
            "pattern": "cpu_single_core_light",
            "cpu": 2,
            "minutes": 10,
            "load": true,
            "metrics": [{"metric": "cpu.temp_c", "min": 40.1, "avg": 55.5, "max": 71.0, "p95": 69.3}],
            "iterations_per_s": 123.456,
            "mismatches": 0,
            "kernel_errors": []
        }))
        .unwrap()
    }

    fn plan() -> Plan {
        serde_json::from_value(serde_json::json!({
            "schema": "aituner.plan/1",
            "goal": "cool_quiet",
            "phases": [{
                "id": "a",
                "knobs": ["cpu.co.core0"],
                "test": {
                    "mode": "idle_only",
                    "patterns": [{"kind": "cpu_single_core_light", "core": "each", "minutes": 5}]
                }
            }]
        }))
        .unwrap()
    }

    fn session() -> Session {
        Session {
            workload_version: WORKLOAD_VERSION,
            goal: Goal::CoolQuiet,
            test_mode: TestMode::IdleOnly,
            user_stopped: false,
            stopped_crash: Some(true),
            goal_pending: false,
            goal_pending_reset: None,
            outdated_plan_of: Some(Goal::CoolQuiet),
            plan: Some(plan()),
            phase_index: 0,
            done_knobs: vec![knob(1)],
            last_event_seq: Some(7),
            unclean_start_id: Some("start".into()),
            running_in: Some("boot-1".into()),
            heard_in: Some("boot-1".into()),
            unsaved_calls: vec![UnsavedCall::new("groq", call(Some(0.5)), NOW)],
            tried_co: vec![TriedCo {
                change: KnobChange {
                    knob: knob(3),
                    value: -10,
                },
                on: TimeOn {
                    boot: Some("boot-1".into()),
                    from_ms: 5,
                    to_ms: Some(9),
                },
                failed: true,
            }],
            slot_held: true,
            retest_first: true,
            loading: Some(LoadMark {
                retest: true,
                baseline: false,
                gain: false,
                kind: PatternKind::CpuAllCoreHeavy,
                cpu: None,
                boot: Some("boot-1".into()),
                over: false,
            }),
            finish_asked: vec![KnobChange {
                knob: "cpu.co.core3".parse().unwrap(),
                value: -15,
            }],
            told_reports: vec![EventKind::RevertFailed {
                message: "again".into(),
            }],
            baseline_deaths: 3,
            baseline_repeats: Repeats {
                times: 2,
                since_ms: Some(DEC_8),
                told: false,
                hot: false,
            },
            load_deaths: vec![LoadDeaths {
                changes: Vec::new(),
                deaths: 3,
                held: true,
                furthest: 2,
                repeats: Repeats {
                    times: 6,
                    since_ms: None,
                    told: true,
                    hot: true,
                },
            }],
            last_consult_ms: DEC_8,
            next_consult_minutes: Some(45),
            last_check_ms: DEC_8_NOON,
            pending_reasons: vec![ConsultReason::Crash, ConsultReason::Rejected],
            pending_events: vec![
                EventBrief::CandidateCrashed {
                    values: BTreeMap::from([(knob(0), -30)]),
                },
                EventBrief::HardwareChanged,
            ],
            pending_rejections: vec![Rejected::Action {
                knob: knob(0),
                value: -99,
                reason: RejectReason::UnknownKnob,
            }],
            trial: Some(PendingTrial {
                changes: vec![KnobChange {
                    knob: knob(0),
                    value: -10,
                }],
                done_after: vec![knob(0)],
                base: BTreeMap::from([(knob(0), -5)]),
                interruptions: 1,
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
            }),
            deferred_trial: Some(PendingTrial {
                changes: vec![KnobChange {
                    knob: knob(1),
                    value: -7,
                }],
                done_after: Vec::new(),
                base: BTreeMap::from([(knob(1), 0)]),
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
            }),
            load_trial: None,
            limit_attempt_after: None,
            limit_break_asks: 0,
            returns_asked: false,
            untried: Untried {
                in_a_row: 1,
                why: Some(NotRunReason::Refused),
                told: vec![NotRunReason::Refused],
            },
            returns_told: [(5, 4)].into(),
            held_trials: Vec::new(),
            rechecked_promotes: Vec::new(),
            owed_step_backs: vec![OwedStepBack {
                knob: knob(1),
                kept: -10,
                target: StepBackTarget::OneStep,
            }],
            candidate_cleanup: None,
            last_judged_candidate_id: None,
            judged_promotes: Vec::new(),
            boost_best_mhz: Some(5_505),
            boost_plateau: true,
            co_recheck: true,
            co_recheck_runs: FinishedRuns::default(),
            co_recheck_hold: RetestHold::default(),
            co_recheck_running: true,
            co_recheck_boot: Some("boot-1".into()),
            co_recheck_kept: vec![KnobChange {
                knob: knob(0),
                value: -10,
            }],
            co_recheck_done: vec![knob(1)],
            co_recheck_absent: vec![KnobChange {
                knob: knob(2),
                value: -5,
            }],
            co_recheck_reopened: true,
            co_seen: vec![SeenCo {
                knob: knob(3),
                value: -5,
                boot: Some("boot-1".into()),
            }],
            co_seen_boot: Some("boot-1".into()),
            limit_crash_streak: 0,
            limit_trials_stopped: false,
            limit_failures: 0,
            gpu_power_return_failures: 0,
            gain: GainState {
                of: BTreeMap::from([(knob(0), -5)]),
                tries: 1,
                ..GainState::default()
            },
            speed: SpeedState {
                reference: Some(SpeedReference {
                    boot: Some("boot-1".into()),
                    factory: BTreeMap::from([(knob(0), 0)]),
                    cooling: BTreeMap::from([(knob(1), 150)]),
                    duration_s: 300,
                    all_core: 1234.5678901234567,
                    single_core: 0.1 + 0.2,
                }),
                half_reference: Some(HalfReference {
                    boot: Some("boot-1".into()),
                    factory: BTreeMap::from([(knob(0), 0)]),
                    cooling: BTreeMap::from([(knob(1), 150)]),
                    duration_s: 300,
                    all_core: 0.7 + 0.1,
                }),
                reference_run: Some(ReferenceRun {
                    candidate_id: "reference-1".into(),
                    gain: false,
                    applied_ms: DEC_8,
                    applied_boot: Some("boot-1".into()),
                    after_seq: 7,
                    failed: true,
                    over: true,
                    slept: true,
                    stopped: false,
                    unread: true,
                    killed: false,
                }),
                remeasured_over_heat: true,
                factory_failures: vec![TrialOutcome::Crashed, TrialOutcome::Mce],
                stop: Some(SpeedStop::FactoryFailure),
                unclear: 2,
                unmeasured_trials: 1,
                tell_unmeasured: true,
            },
            invalid_answers: 2,
            rejected_only_consults: 1,
            revision_only_consults: 2,
            idle_consults: 3,
            last_look_ms: DEC_8_NOON,
            factory_reset_seen: true,
            retry_exam: Some(7),
            stage: Stage::Waiting,
            waiting: Some(WaitReason::CallLimit),
        }
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The database holds every prompt and answer: nobody else reads it.
    #[test]
    fn history_is_private_to_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("not/yet/there");
        let store = HistoryStore::open_in(&data_dir).unwrap();
        store.save_session(&session()).unwrap();
        assert_eq!(mode(&data_dir), 0o700);
        assert_eq!(mode(&data_dir.join("history.db")), 0o600);
        drop(store);

        // One made by an earlier version, readable by others, is closed.
        std::fs::set_permissions(
            data_dir.join("history.db"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        HistoryStore::open_in(&data_dir).unwrap();
        assert_eq!(mode(&data_dir.join("history.db")), 0o600);
    }

    #[test]
    fn history_directory_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("not/yet/there");
        HistoryStore::open_in(&data_dir)
            .unwrap()
            .save_session(&session())
            .unwrap();
        let again = HistoryStore::open(&data_dir.join("history.db")).unwrap();
        assert_eq!(again.load_session().unwrap(), Some(session()));
    }

    #[test]
    fn store_round_trips_session() {
        let store = store();
        assert_eq!(store.load_session().unwrap(), None);
        let mut session = session();
        store.save_session(&session).unwrap();
        assert_eq!(store.load_session().unwrap(), Some(session.clone()));

        session.phase_index = 1;
        session.trial = None;
        store.save_session(&session).unwrap();
        assert_eq!(store.load_session().unwrap(), Some(session));
    }

    #[test]
    fn session_monitors_after_the_last_phase() {
        let mut session = session();
        assert!(!session.is_monitoring());
        session.phase_index = 1;
        assert!(session.is_monitoring());
        session.plan = None;
        assert!(!session.is_monitoring());
    }

    #[test]
    fn month_cost_sums_known_and_counts_unknown() {
        let store = store();
        assert_eq!(
            store.month_cost(DEC_8).unwrap(),
            MonthCost {
                usd: 0.0,
                unknown_calls: 0
            }
        );
        for (cost, at) in [
            (Some(0.5), DEC_1),
            (None, DEC_8),
            (Some(0.25), JAN_1 - 1),
            (Some(9.0), NOV_30_NOON),
            (Some(9.0), DEC_1 - 1),
            (Some(9.0), JAN_1),
        ] {
            store.record_call("openrouter", &call(cost), at).unwrap();
        }
        assert_eq!(
            store.month_cost(DEC_8_NOON).unwrap(),
            MonthCost {
                usd: 0.75,
                unknown_calls: 1
            }
        );
        assert_eq!(store.month_cost(NOV_1).unwrap().usd, 18.0);
    }

    #[test]
    fn calls_on_day_counts_utc_day() {
        let store = store();
        for at in [DEC_8 - 1, DEC_8, DEC_8_NOON, DEC_9 - 1, DEC_9] {
            store.record_call("groq", &call(None), at).unwrap();
        }
        assert_eq!(store.calls_on_day(DEC_8_NOON).unwrap(), 3);
        assert_eq!(store.calls_on_day(DEC_9).unwrap(), 1);
        assert_eq!(store.calls_on_day(JAN_1).unwrap(), 0);
    }

    #[test]
    fn failed_call_is_stored_as_not_ok() {
        let store = store();
        let failed = CallRecord {
            response: Err("the provider is rate limiting requests".into()),
            usage: None,
            model: None,
            failure: Some(CallFailure::RateLimited),
            ..call(None)
        };
        store.record_call("groq", &failed, DEC_8).unwrap();
        let row = store
            .conn
            .query_row(
                "SELECT ok, response_text, prompt_tokens, completion_tokens, cost_usd,
                        model, provider, purpose, request_json FROM llm_calls",
                [],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<u32>>(2)?,
                        row.get::<_, Option<u32>>(3)?,
                        row.get::<_, Option<f64>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, String>(8)?,
                    ))
                },
            )
            .unwrap();
        assert!(!row.0);
        assert_eq!(row.1, "the provider is rate limiting requests");
        assert_eq!((row.2, row.3, row.4, row.5), (None, None, None, None));
        assert_eq!((row.6.as_str(), row.7.as_str()), ("groq", "decision"));
        let request: Vec<ChatMessage> = serde_json::from_str(&row.8).unwrap();
        assert_eq!(request, failed.request);
        assert_eq!(store.month_cost(DEC_8).unwrap().unknown_calls, 1);
    }

    fn failed_call(failure: CallFailure) -> CallRecord {
        CallRecord {
            response: Err("the message says something else".into()),
            usage: None,
            model: None,
            failure: Some(failure),
            ..call(None)
        }
    }

    #[test]
    fn every_failure_kind_is_stored_and_read_back() {
        let store = store();
        let kinds = [
            CallFailure::Unreachable,
            CallFailure::Timeout,
            CallFailure::RateLimited,
            CallFailure::Auth,
            CallFailure::Http { status: 503 },
            CallFailure::BadResponse,
        ];
        for (at, kind) in (DEC_8..).zip(kinds) {
            store.record_call("fake", &failed_call(kind), at).unwrap();
        }
        store.record_call("fake", &call(None), DEC_8_NOON).unwrap();

        let mut expected: Vec<_> = kinds.into_iter().map(Some).collect();
        expected.push(None);
        assert_eq!(store.call_failures().unwrap(), expected);
    }

    #[test]
    fn only_unreachable_calls_are_not_counted() {
        let store = store();
        store
            .record_call("fake", &failed_call(CallFailure::Unreachable), DEC_8)
            .unwrap();
        assert_eq!(store.calls_on_day(DEC_8).unwrap(), 0);
        assert_eq!(store.month_cost(DEC_8).unwrap().unknown_calls, 0);

        for kind in [
            CallFailure::Timeout,
            CallFailure::RateLimited,
            CallFailure::Auth,
            CallFailure::Http { status: 400 },
            CallFailure::BadResponse,
        ] {
            store
                .record_call("fake", &failed_call(kind), DEC_8)
                .unwrap();
        }
        store.record_call("fake", &call(Some(0.5)), DEC_8).unwrap();

        assert_eq!(store.calls_on_day(DEC_8).unwrap(), 6);
        let cost = store.month_cost(DEC_8).unwrap();
        assert_eq!((cost.usd, cost.unknown_calls), (0.5, 5));
    }

    #[test]
    fn a_paid_failed_call_counts_toward_the_month() {
        let store = store();
        let mut paid = failed_call(CallFailure::BadResponse);
        paid.usage = Some(Usage {
            prompt_tokens: 10,
            completion_tokens: 0,
            cost_usd: Some(0.25),
        });
        store.record_call("fake", &paid, DEC_8).unwrap();
        let cost = store.month_cost(DEC_8).unwrap();
        assert_eq!((cost.usd, cost.unknown_calls), (0.25, 0));
    }

    #[test]
    fn the_third_goal_is_stored_as_highest_performance() {
        let store = store();
        store
            .record_trial(&TrialRecord {
                goal: Goal::HighestPerformance,
                ..trial(0, -5, TrialOutcome::Passed, DEC_8)
            })
            .unwrap();
        store
            .save_plan(
                &Plan {
                    goal: Goal::HighestPerformance,
                    ..plan()
                },
                DEC_8,
            )
            .unwrap();
        for table in ["trials", "plans"] {
            let goal: String = store
                .conn
                .query_row(&format!("SELECT goal FROM {table}"), [], |row| row.get(0))
                .unwrap();
            assert_eq!(goal, "highest_performance", "{table}");
        }
    }

    #[test]
    fn plan_decision_and_review_round_trip() {
        let store = store();
        let plan = plan();
        store.save_plan(&plan, DEC_8).unwrap();
        let (goal, json): (String, String) = store
            .conn
            .query_row("SELECT goal, json FROM plans", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(goal, "cool_quiet");
        assert_eq!(serde_json::from_str::<Plan>(&json).unwrap(), plan);

        let done = MarkDone {
            knob: knob(1),
            final_value: -12,
        };
        let change = KnobChange {
            knob: knob(0),
            value: -10,
        };
        let decision = Decision {
            schema: DECISION_SCHEMA.into(),
            actions: vec![change.clone()],
            mark_done: vec![done.clone()],
            plan_revision: Some(plan),
            explain: "why".into(),
            next_consult_minutes: Some(999),
            max_slowdown_pct: Some(20),
        };
        let review = DecisionReview {
            accepted: vec![change],
            done: vec![done],
            rejected: vec![Rejected::NextConsult {
                value: 999,
                min: 5,
                max: 360,
            }],
            next_consult_minutes: None,
        };
        store.save_decision(&decision, &review, DEC_8).unwrap();
        let (json, review_json): (String, String) = store
            .conn
            .query_row("SELECT json, review_json FROM decisions", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(serde_json::from_str::<Decision>(&json).unwrap(), decision);
        assert_eq!(
            serde_json::from_str::<DecisionReview>(&review_json).unwrap(),
            review
        );
    }

    /// An earlier version rounded a loss of 3.4 percent to 3.
    #[test]
    fn a_value_that_was_too_slow_is_shown_above_what_was_accepted() {
        let store = HistoryStore::open_in_memory().unwrap();
        for (at, (outcome, slowdown, accepted)) in [
            (TrialOutcome::TooSlow, 3, 3),
            (TrialOutcome::TooSlow, 12, 3),
            (TrialOutcome::Passed, 3, 3),
        ]
        .into_iter()
        .enumerate()
        {
            let measured = Measured {
                accepted_pct: accepted,
                ..measurement(slowdown)
            };
            store
                .record_trial(&TrialRecord {
                    goal: Goal::CoolQuiet,
                    knob: "cpu.ppt_w".parse().unwrap(),
                    value: 65,
                    outcome,
                    at_unix_ms: at as u64,
                    measured: Some(measured),
                    loads: None,
                })
                .unwrap();
        }
        let trials = store.trials().unwrap();
        let shown = trials.iter().map(|t| t.measured.as_ref().unwrap());
        let shown: Vec<i32> = shown.map(|m| m.slowdown_pct).collect();
        assert_eq!(shown, [4, 12, 3]);
    }

    #[test]
    fn history_for_prompt_keeps_latest_per_value_and_limits() {
        use TrialOutcome::{ComputeMismatch, Interrupted, Mce, Passed, Rejected, Thermal};
        let store = store();
        let other_goal = TrialRecord {
            goal: Goal::HighestPerformance,
            ..trial(0, -10, Passed, 60)
        };
        for t in [
            // Never failed: the newest row stands, whatever its goal.
            trial(0, -10, Thermal, 10),
            other_goal.clone(),
            // Failed twice: the newer failure is not hidden by later rows.
            trial(0, -20, Mce, 20),
            trial(0, -20, ComputeMismatch, 30),
            trial(0, -20, Passed, 70),
            trial(0, -20, Rejected, 80),
            // The same value of another knob is a row of its own.
            trial(1, -10, Interrupted, 50),
        ] {
            store.record_trial(&t).unwrap();
        }
        let all = vec![
            other_goal,
            trial(1, -10, Interrupted, 50),
            trial(0, -20, ComputeMismatch, 30),
        ];
        assert_eq!(
            store.history_for_prompt(200, &present_factory()).unwrap(),
            all
        );
        assert_eq!(
            store.history_for_prompt(2, &present_factory()).unwrap(),
            all[..2]
        );
    }

    fn ppt() -> KnobId {
        KnobId::try_from("cpu.ppt_w").unwrap()
    }

    fn present_factory() -> BTreeMap<KnobId, i32> {
        BTreeMap::from([(ppt(), 162), (knob(0), 0)])
    }

    fn measurement(slowdown_pct: i32) -> Measured {
        Measured {
            slowdown_pct,
            accepted_pct: 8,
            limits: BTreeMap::from([(ppt(), 90)]),
            co: BTreeMap::from([(knob(0), -10)]),
            factory: present_factory(),
            package_w: Some(88),
            max_temp_c: None,
        }
    }

    /// Records `rows` of one value of `knob` in order and returns the rows the
    /// history shows for it, as their positions in `rows`, newest first.
    fn shown_all(knob: &KnobId, rows: &[(TrialOutcome, Option<i32>)]) -> Vec<usize> {
        let store = store();
        for (at, &(outcome, slowdown)) in rows.iter().enumerate() {
            store
                .record_trial(&TrialRecord {
                    knob: knob.clone(),
                    measured: slowdown.map(measurement),
                    ..trial(0, 90, outcome, at as u64)
                })
                .unwrap();
        }
        // Each row was written at its position.
        let history = store.history_for_prompt(10, &present_factory()).unwrap();
        history
            .iter()
            .map(|row| usize::try_from(row.at_unix_ms).unwrap())
            .collect()
    }

    /// [`shown_all`] where one row is expected.
    fn shown(knob: &KnobId, rows: &[(TrialOutcome, Option<i32>)]) -> usize {
        let all = shown_all(knob, rows);
        assert_eq!(all.len(), 1, "{rows:?}: {all:?}");
        all[0]
    }

    #[test]
    fn a_measured_result_is_not_hidden_by_rows_without_evidence() {
        use TrialOutcome::*;
        for knob in [ppt(), knob(0)] {
            for later in [Untested, Interrupted, Rejected] {
                for (first, slowdown) in [(Passed, Some(2)), (TooSlow, Some(12)), (TooSlow, None)] {
                    assert_eq!(
                        shown(&knob, &[(first, slowdown), (later, None)]),
                        0,
                        "{knob:?} {first:?} {slowdown:?} then {later:?}"
                    );
                }
                for failure in [
                    Mce,
                    NvidiaXid,
                    ComputeMismatch,
                    LoadCrashed,
                    Crashed,
                    Overheated,
                ] {
                    assert_eq!(shown(&knob, &[(failure, None), (later, None)]), 0);
                }
                // A pass nobody measured is no such result.
                assert_eq!(shown(&knob, &[(Passed, None), (later, None)]), 1);
            }
        }
    }

    #[test]
    fn a_pass_without_a_measurement_does_not_replace_a_measured_result() {
        use TrialOutcome::*;
        for (first, slowdown) in [(Passed, Some(2)), (TooSlow, Some(12))] {
            assert_eq!(shown(&ppt(), &[(first, slowdown), (Passed, None)]), 0);
        }
    }

    #[test]
    fn a_newer_measured_or_failed_result_replaces_a_measured_one() {
        use TrialOutcome::*;
        for (first, second) in [
            ((Passed, Some(2)), (TooSlow, Some(12))),
            ((TooSlow, Some(12)), (Passed, Some(2))),
            ((Passed, Some(2)), (Passed, Some(4))),
        ] {
            assert_eq!(shown(&ppt(), &[first, second]), 1, "{first:?} {second:?}");
        }
        for (first, second) in [
            ((Passed, Some(2)), (Crashed, None)),
            ((TooSlow, Some(12)), (Mce, None)),
        ] {
            assert_eq!(
                shown_all(&ppt(), &[first, second]),
                [1, 0],
                "{first:?} {second:?}"
            );
        }
    }

    #[test]
    fn a_later_pass_replaces_a_crash_of_a_limit_knob_only() {
        use TrialOutcome::*;
        let boost = KnobId::try_from("cpu.boost_limit_mhz").unwrap();
        for limit in [ppt(), boost] {
            assert_eq!(shown(&limit, &[(Crashed, None), (Passed, None)]), 1);
            assert_eq!(shown(&limit, &[(Crashed, None), (Passed, Some(2))]), 1);
            // What tells nothing does not bring back the crash, nor hide
            // that the value passed since.
            for later in [Untested, Interrupted, Rejected] {
                assert_eq!(
                    shown(&limit, &[(Crashed, None), (Passed, None), (later, None)]),
                    1,
                    "{later:?}"
                );
            }
            assert_eq!(
                shown(
                    &limit,
                    &[
                        (Crashed, None),
                        (Passed, None),
                        (Passed, None),
                        (Untested, None)
                    ]
                ),
                2
            );
            assert_eq!(
                shown(
                    &limit,
                    &[
                        (Crashed, None),
                        (Passed, None),
                        (Crashed, None),
                        (Untested, None)
                    ]
                ),
                2
            );
            assert_eq!(
                shown(
                    &limit,
                    &[(Crashed, None), (Passed, Some(2)), (Untested, None)]
                ),
                1
            );
            // Only a crash, and only a pass.
            for failure in [Mce, NvidiaXid, ComputeMismatch, LoadCrashed, Overheated] {
                assert_eq!(shown(&limit, &[(failure, None), (Passed, None)]), 0);
            }
            assert_eq!(
                shown_all(&limit, &[(Crashed, None), (TooSlow, Some(12))]),
                [1, 0]
            );
        }
        let gpu = KnobId::try_from("gpu.power_limit_w").unwrap();
        for other in [knob(0), gpu] {
            assert_eq!(
                shown_all(&other, &[(Crashed, None), (Passed, Some(2))]),
                [1, 0]
            );
        }
    }

    /// Rows, then what is shown of a limit knob and of another one.
    type Case = (
        Vec<(TrialOutcome, Option<i32>)>,
        &'static [usize],
        &'static [usize],
    );

    #[test]
    fn the_history_of_a_value_is_chosen_from_all_its_rows() {
        use TrialOutcome::*;
        let crash = (Crashed, None);
        let pass = (Passed, None);
        let fast = (Passed, Some(2));
        let slow = (TooSlow, Some(12));
        let slow_unrecorded = (TooSlow, None);
        let thermal = (Thermal, None);
        let back = (SteppedBack, None);
        let untested = (Untested, None);
        let cut = (Interrupted, None);
        let refused = (Rejected, None);

        let mut table: Vec<Case> = vec![
            // A failure and a measured result are both shown.
            (vec![crash, slow], &[1, 0], &[1, 0]),
            (vec![fast, crash, slow], &[2, 1], &[2, 1]),
            (vec![(Mce, None), fast, thermal], &[1, 0], &[1, 0]),
            (vec![slow, crash, pass], &[0], &[1, 0]),
            (vec![fast, crash, pass, untested], &[0], &[1, 0]),
            // A failing row is no measured result of its own.
            (vec![(Crashed, Some(2)), pass], &[1], &[0]),
            // A newer thermal or stepped-back row stands beside the figures.
            (vec![slow, thermal, pass], &[1, 0], &[1, 0]),
            (vec![slow_unrecorded, back, pass], &[1, 0], &[1, 0]),
            (vec![fast, thermal, back, untested], &[2, 0], &[2, 0]),
            (vec![fast, back, thermal, cut], &[2, 0], &[2, 0]),
            (vec![thermal, fast], &[1], &[1]),
            // With neither, a thermal or stepped-back row outlasts silence.
            (vec![thermal, untested], &[0], &[0]),
            (vec![back, refused, cut], &[0], &[0]),
            (vec![pass, thermal, untested, refused], &[1], &[1]),
            (vec![thermal, pass, untested], &[1], &[1]),
            (vec![back, pass, cut, untested], &[1], &[1]),
            (vec![pass, thermal, pass, refused], &[2], &[2]),
            (vec![pass, untested], &[1], &[1]),
            (vec![untested, cut], &[1], &[1]),
            // Passes and crashes in turn.
            (vec![crash, pass, thermal, untested], &[2], &[0]),
            (vec![crash, pass, crash, pass], &[3], &[2]),
            (vec![crash, (Mce, None), pass, crash], &[3], &[3]),
            (vec![(Mce, None), pass, crash, pass], &[0], &[2]),
        ];
        // Only a crash is outlived: any other failure stays behind it.
        for failure in [Mce, NvidiaXid, ComputeMismatch, LoadCrashed, Overheated] {
            let failure = (failure, None);
            table.push((vec![failure, crash, pass], &[0], &[1]));
            table.push((vec![failure, crash, pass, untested], &[0], &[1]));
        }
        // Silence after a measured result and a thermal or stepped-back row.
        for figures in [fast, slow] {
            for hot in [thermal, back] {
                for silent in [untested, cut, refused] {
                    table.push((vec![figures, hot, silent], &[1, 0], &[1, 0]));
                }
            }
        }
        let mut wrong = Vec::new();
        for (rows, limit, other) in table {
            for (knob, expected) in [(ppt(), limit), (knob(0), other)] {
                let got = shown_all(&knob, &rows);
                if got != expected {
                    let knob = knob.as_str();
                    wrong.push(format!("{knob} {rows:?}: {got:?}, not {expected:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    #[test]
    fn the_history_counts_both_rows_of_a_value_against_the_limit() {
        let store = store();
        let rows = [
            trial(0, -20, TrialOutcome::Mce, 0),
            trial(0, -10, TrialOutcome::Passed, 1),
            trial(0, -20, TrialOutcome::TooSlow, 2),
        ];
        for row in &rows {
            store.record_trial(row).unwrap();
        }
        let shown = |limit| {
            let history = store.history_for_prompt(limit, &present_factory()).unwrap();
            let at = history.iter().map(|row| row.at_unix_ms);
            at.collect::<Vec<_>>()
        };
        assert_eq!(shown(10), [2, 1, 0]);
        // Both rows of one value, and none of them where only one has room.
        assert_eq!(shown(2), [2, 0]);
        assert!(shown(1).is_empty());
    }

    #[test]
    fn a_measurement_under_other_factory_values_is_not_shown_as_valid() {
        use TrialOutcome::*;
        let mut lowered = present_factory();
        lowered.insert(ppt(), 142);
        let mut fewer = present_factory();
        fewer.remove(&knob(0));
        for present in [lowered, fewer] {
            let store = store();
            for (at, (value, outcome, slowdown)) in [
                (90, Passed, Some(2)),
                (80, TooSlow, Some(12)),
                (70, TooSlow, Some(30)),
                (70, Untested, None),
                (60, Mce, None),
                (60, TooSlow, Some(40)),
            ]
            .into_iter()
            .enumerate()
            {
                let row = TrialRecord {
                    knob: ppt(),
                    measured: slowdown.map(measurement),
                    ..trial(0, value, outcome, at as u64)
                };
                store.record_trial(&row).unwrap();
            }
            let shown: Vec<_> = store
                .history_for_prompt(10, &present)
                .unwrap()
                .into_iter()
                .map(|row| (row.value, row.outcome, row.measured))
                .collect();
            let expected = [(60, Mce, None), (70, Untested, None), (90, Passed, None)];
            assert_eq!(shown, expected);
            // The record itself stays.
            assert_eq!(store.trials().unwrap()[1].measured, Some(measurement(12)));
        }
    }

    #[test]
    fn a_shown_measurement_carries_only_what_was_off_factory() {
        let store = store();
        let tdc = KnobId::try_from("cpu.tdc_a").unwrap();
        let mut present = present_factory();
        present.insert(tdc.clone(), 110);
        present.insert(knob(1), 0);
        let mut full = measurement(5);
        full.limits.insert(tdc, 110);
        full.co.insert(knob(1), 0);
        full.factory = present.clone();
        let row = TrialRecord {
            knob: ppt(),
            measured: Some(full),
            ..trial(0, 90, TrialOutcome::Passed, 1)
        };
        store.record_trial(&row).unwrap();
        let shown = store.history_for_prompt(10, &present).unwrap();
        let told = serde_json::to_value(&shown[0].measured).unwrap();
        assert_eq!(
            told,
            serde_json::json!({
                "slowdown_pct": 5,
                "accepted_pct": 8,
                "limits": {"cpu.ppt_w": 90},
                "co": {"cpu.co.core0": -10},
                "package_w": 88,
                "max_temp_c": null
            })
        );
        let back: Option<Measured> = serde_json::from_value(told).unwrap();
        assert_eq!(back, shown[0].measured);
    }

    #[test]
    fn a_later_pass_does_not_take_a_crash_out_of_the_failure_points() {
        let store = store();
        for (value, outcome, at) in [
            (90, TrialOutcome::Crashed, 1),
            (90, TrialOutcome::Passed, 2),
            (80, TrialOutcome::TooSlow, 3),
        ] {
            store
                .record_trial(&TrialRecord {
                    knob: ppt(),
                    ..trial(0, value, outcome, at)
                })
                .unwrap();
        }
        assert_eq!(
            store.failure_points().unwrap(),
            BTreeMap::from([(ppt(), vec![90])])
        );
    }

    #[test]
    fn a_measurement_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let record = TrialRecord {
            knob: ppt(),
            measured: Some(measurement(-1)),
            ..trial(0, 90, TrialOutcome::Passed, DEC_8)
        };
        HistoryStore::open(&path)
            .unwrap()
            .record_trial(&record)
            .unwrap();
        let reopened = HistoryStore::open(&path).unwrap();
        assert_eq!(reopened.trials().unwrap(), vec![record]);
    }

    #[test]
    fn failure_points_collects_failures_only() {
        use TrialOutcome::*;
        let store = store();
        for (at, (core, value, outcome)) in [
            (0, -20, Mce),
            (0, -30, Crashed),
            (0, -20, Crashed),
            (1, -15, NvidiaXid),
            (1, -25, ComputeMismatch),
            (2, -5, Passed),
            (2, -6, Thermal),
            (2, -7, Rejected),
            (2, -8, Interrupted),
            (2, -9, SteppedBack),
            (3, -4, Overheated),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .record_trial(&trial(core, value, outcome, at as u64))
                .unwrap();
        }
        assert_eq!(
            store.failure_points().unwrap(),
            BTreeMap::from([
                (knob(0), vec![-30, -20]),
                (knob(1), vec![-25, -15]),
                (knob(3), vec![-4]),
            ])
        );
    }

    #[test]
    fn windows_since_keeps_latest_and_limits() {
        let store = store();
        for (id, at) in [("a", 10), ("b", 20), ("c", 30), ("d", 40)] {
            store.record_window(&window(id), at).unwrap();
        }
        assert_eq!(
            store.windows_since(20, 2).unwrap(),
            vec![window("c"), window("d")]
        );
        assert_eq!(
            store.windows_since(20, 20).unwrap(),
            vec![window("b"), window("c"), window("d")]
        );
        assert!(store.windows_since(41, 20).unwrap().is_empty());
    }

    #[test]
    fn baseline_round_trips() {
        let store = store();
        assert_eq!(store.load_baseline().unwrap(), None);
        store.save_baseline(false, &[window("old")], DEC_1).unwrap();
        let windows = vec![window("a"), window("b")];
        store.save_baseline(true, &windows, DEC_8).unwrap();
        assert_eq!(store.load_baseline().unwrap(), Some((true, windows)));
    }

    #[test]
    fn trials_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let record = trial(0, -10, TrialOutcome::Passed, DEC_8);
        HistoryStore::open(&path)
            .unwrap()
            .record_trial(&record)
            .unwrap();
        let reopened = HistoryStore::open(&path).unwrap();
        assert_eq!(reopened.trials().unwrap(), vec![record]);
    }

    #[test]
    fn schema_version_is_4() {
        assert_eq!(version(&store().conn), 4);
    }

    fn version(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn unknown_schema_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA user_version = 5")
            .unwrap();
        assert!(matches!(
            HistoryStore::open(&path),
            Err(StoreError::Version(5))
        ));
        assert_eq!(version(&Connection::open(&path).unwrap()), 5);
    }

    /// The tables of a database made before the exam verdicts were kept and
    /// before failed calls were stored with their kind.
    const OLD_V1: &str = "
        CREATE TABLE llm_calls (
            id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, provider TEXT NOT NULL,
            model TEXT, purpose TEXT NOT NULL, prompt_tokens INTEGER,
            completion_tokens INTEGER, cost_usd REAL, request_json TEXT NOT NULL,
            response_text TEXT NOT NULL, ok INTEGER NOT NULL
        );
        CREATE TABLE plans (
            id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, goal TEXT NOT NULL,
            json TEXT NOT NULL
        );
        CREATE TABLE decisions (
            id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, json TEXT NOT NULL,
            review_json TEXT NOT NULL
        );
        CREATE TABLE trials (
            id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, goal TEXT NOT NULL,
            knob TEXT NOT NULL, value INTEGER NOT NULL, outcome TEXT NOT NULL
        );
        CREATE TABLE windows (
            id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, phase_id TEXT NOT NULL,
            json TEXT NOT NULL
        );
        CREATE TABLE baseline (
            id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, at_factory INTEGER NOT NULL,
            json TEXT NOT NULL
        );
        CREATE TABLE session (key TEXT PRIMARY KEY, json TEXT NOT NULL);
        INSERT INTO llm_calls (at_ms, provider, model, purpose, request_json, response_text, ok)
            VALUES (1796688600000, 'openrouter', 'm', 'plan', '[]', 'old answer', 1);
        INSERT INTO trials (at_ms, goal, knob, value, outcome)
            VALUES (1796688600000, 'cool_quiet', 'cpu.co.core0', -5, 'passed');
        PRAGMA user_version = 1;";

    fn old_database(schema: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(schema)
            .unwrap();
        (dir, path)
    }

    #[test]
    fn a_v1_database_is_migrated_and_keeps_its_rows() {
        let (_dir, path) = old_database(OLD_V1);

        let store = HistoryStore::open(&path).unwrap();

        assert_eq!(version(&store.conn), 4);
        // What was there is still there.
        assert_eq!(store.trials().unwrap().len(), 1);
        assert_eq!(store.trials().unwrap()[0].measured, None);
        // And a measurement can now be kept.
        store
            .record_trial(&TrialRecord {
                measured: Some(measurement(2)),
                ..trial(0, -6, TrialOutcome::Passed, NOW)
            })
            .unwrap();
        assert_eq!(store.trials().unwrap()[1].measured, Some(measurement(2)));
        assert_eq!(store.calls_on_day(1_796_688_600_000).unwrap(), 1);
        // A failed call can now be stored with its kind.
        store
            .record_call(
                "openrouter",
                &failed_call(CallFailure::Http { status: 401 }),
                NOW,
            )
            .unwrap();
        assert_eq!(
            store.call_failures().unwrap(),
            [None, Some(CallFailure::Http { status: 401 })]
        );
        // And a verdict can be kept.
        assert!(!store.is_qualified("openrouter", "m").unwrap());
        store
            .record_qualification(
                "openrouter",
                "m",
                true,
                true,
                "all 3 situations passed",
                NOW,
            )
            .unwrap();
        assert!(store.is_qualified("openrouter", "m").unwrap());
        drop(store);

        // Opened again, it is a current database and is left as it is.
        let again = HistoryStore::open(&path).unwrap();
        assert_eq!(version(&again.conn), 4);
        assert!(again.is_qualified("openrouter", "m").unwrap());
        assert_eq!(again.trials().unwrap().len(), 2);
    }

    #[test]
    fn a_v1_database_that_already_has_the_call_columns_is_migrated() {
        // Made by a build that had the columns but not the verdict table.
        let schema = OLD_V1
            .replace("ok INTEGER NOT NULL", "ok INTEGER NOT NULL, failure TEXT")
            .replace(
                "response_text TEXT NOT NULL,",
                "response_text TEXT NOT NULL, http_status INTEGER,",
            );
        let (_dir, path) = old_database(&schema);

        let store = HistoryStore::open(&path).unwrap();

        assert_eq!(version(&store.conn), 4);
        store
            .record_call("openrouter", &failed_call(CallFailure::Timeout), NOW)
            .unwrap();
        store
            .record_qualification("openrouter", "m", false, true, "failed: x", NOW)
            .unwrap();
        assert_eq!(store.qualifications().unwrap().len(), 1);
    }

    /// The brain and its command line tool may open the file at once.
    #[test]
    fn two_programs_open_a_new_or_an_old_database_at_the_same_moment() {
        for old in [None, Some(OLD_V1.to_owned()), Some(old_v2())] {
            for round in 0..20 {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("history.db");
                if let Some(schema) = &old {
                    let made = Connection::open(&path).unwrap();
                    made.execute_batch(schema).unwrap();
                }
                let start = std::sync::Barrier::new(2);
                std::thread::scope(|threads| {
                    let open = || {
                        start.wait();
                        HistoryStore::open(&path).map(|store| version(&store.conn))
                    };
                    let both = [threads.spawn(open), threads.spawn(open)];
                    for opened in both {
                        let opened = opened.join().unwrap();
                        assert_eq!(opened.expect("opens"), 4, "round {round}");
                    }
                });
            }
        }
    }

    /// A commit right before a hard freeze must not be undone: the directory
    /// is synced too once the journal is deleted.
    #[test]
    fn a_commit_lasts_through_a_power_loss() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&dir.path().join("history.db")).unwrap();
        let pragma = |name: &str| -> i64 {
            let ask = format!("PRAGMA {name}");
            store.conn.query_row(&ask, [], |row| row.get(0)).unwrap()
        };
        const EXTRA: i64 = 3;
        assert_eq!(pragma("synchronous"), EXTRA);
        assert!(pragma("busy_timeout") >= 1000);
    }

    #[test]
    fn a_current_database_is_opened_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let first = HistoryStore::open(&path).unwrap();
        first
            .record_qualification("groq", "m", true, true, "all 3 situations passed", NOW)
            .unwrap();
        drop(first);

        let second = HistoryStore::open(&path).unwrap();

        assert_eq!(version(&second.conn), 4);
        assert!(second.is_qualified("groq", "m").unwrap());
    }

    /// The tables of a version 2 database, holding one trial and one verdict.
    fn old_v2() -> String {
        OLD_V1
            .replace("ok INTEGER NOT NULL", "ok INTEGER NOT NULL, failure TEXT")
            .replace(
                "response_text TEXT NOT NULL,",
                "response_text TEXT NOT NULL, http_status INTEGER,",
            )
            .replace(
                "PRAGMA user_version = 1;",
                &format!(
                    "{QUALIFICATIONS}
                     INSERT INTO qualifications (at_ms, provider, model, passed, summary)
                         VALUES (1796688600000, 'groq', 'm', 1, 'passed');
                     PRAGMA user_version = 2;"
                ),
            )
    }

    #[test]
    fn a_v2_database_is_migrated_and_keeps_its_rows() {
        let (_dir, path) = old_database(&old_v2());

        let store = HistoryStore::open(&path).unwrap();

        assert_eq!(version(&store.conn), 4);
        assert!(store.is_qualified("groq", "m").unwrap());
        // That exam did not show the rules of real hardware.
        let on_real = |store: &HistoryStore| store.latest_verdict("groq", "m", true).unwrap();
        assert_eq!(on_real(&store), (Some(1), Verdict::Unexamined));
        let old = store.trials().unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!((old[0].value, old[0].measured.clone()), (-5, None));
        let record = TrialRecord {
            measured: Some(measurement(2)),
            ..trial(0, -6, TrialOutcome::Passed, NOW)
        };
        store.record_trial(&record).unwrap();
        assert_eq!(store.trials().unwrap()[1], record);
        store
            .record_qualification("groq", "m", true, true, "all passed", NOW)
            .unwrap();
        assert_eq!(on_real(&store), (Some(2), Verdict::Passed));
        // Who fails is trusted nowhere.
        store
            .record_qualification("groq", "m", false, false, "failed", NOW)
            .unwrap();
        assert_eq!(on_real(&store), (Some(3), Verdict::Failed));
    }

    /// The tables of a version 3 database: a passed core value and a limit
    /// with its measurement.
    fn old_v3() -> String {
        let measured = serde_json::to_string(&measurement(2)).unwrap();
        old_v2()
            .replace("outcome TEXT NOT NULL", "outcome TEXT NOT NULL, measured TEXT")
            .replace(
                "PRAGMA user_version = 2;",
                &format!(
                    "INSERT INTO trials (at_ms, goal, knob, value, outcome, measured)
                         VALUES (1796688600001, 'cool_quiet', 'cpu.ppt_w', 80, 'passed', '{measured}');
                     PRAGMA user_version = 3;"
                ),
            )
    }

    fn passed_loads() -> PassedLoads {
        PassedLoads::Finished(vec![
            FinishedLoad {
                kind: PatternKind::CpuTransitions,
                period_ms: Some(2000),
                minutes: 2,
            },
            FinishedLoad {
                kind: PatternKind::CpuAllCoreHeavy,
                period_ms: None,
                minutes: 5,
            },
        ])
    }

    /// Of every older version: its rows say nothing of loads and still load,
    /// and a new one keeps them.
    #[test]
    fn rows_from_before_the_loads_were_kept_still_load() {
        for old in [OLD_V1.to_owned(), old_v2(), old_v3()] {
            let (_dir, path) = old_database(&old);
            let store = HistoryStore::open(&path).unwrap();
            assert_eq!(version(&store.conn), 4);
            let before = store.trials().unwrap();
            assert_eq!((before[0].value, before[0].loads.clone()), (-5, None));
            assert!(before.iter().all(|t| t.loads.is_none()));
            let record = TrialRecord {
                loads: Some(passed_loads()),
                ..trial(0, -6, TrialOutcome::Passed, NOW + 10)
            };
            store.record_trial(&record).unwrap();
            drop(store);
            let store = HistoryStore::open(&path).unwrap();
            assert_eq!(store.trials().unwrap().last(), Some(&record));
            // They go to the model with the row.
            let shown = store.history_for_prompt(10, &BTreeMap::new()).unwrap();
            assert_eq!(shown[0].loads, Some(passed_loads()));
        }
        let (_dir, path) = old_database(&old_v3());
        let store = HistoryStore::open(&path).unwrap();
        // The measurement is one of earlier loads: it is kept, but not used.
        let stored = store.stored_trials().unwrap();
        assert_eq!(stored[1].trial.measured, Some(measurement(2)));
        assert_eq!(store.trials().unwrap()[1].measured, None);
    }

    /// The tables of a version 4 database from before the loads had a version,
    /// with a baseline, windows and passed values.
    fn before_the_workload_version() -> String {
        let loads = serde_json::to_string(&passed_loads()).unwrap();
        let run = serde_json::to_string(&window("run")).unwrap();
        let watched = serde_json::to_string(&watched()).unwrap();
        old_v3()
            .replace("measured TEXT", "measured TEXT, loads TEXT")
            .replace(
                "PRAGMA user_version = 3;",
                &format!(
                    "INSERT INTO trials (at_ms, goal, knob, value, outcome, loads) VALUES
                         (1796688600002, 'cool_quiet', 'cpu.co.core1', -5, 'passed', '{loads}'),
                         (1796688600003, 'cool_quiet', 'cpu.co.core2', -5, 'passed', '[]'),
                         (1796688600004, 'cool_quiet', 'cpu.co.core3', -5, 'mce', NULL);
                     INSERT INTO windows (at_ms, phase_id, json) VALUES
                         (1, 'run', '{run}'), (2, 'watched', '{watched}');
                     INSERT INTO baseline (at_ms, at_factory, json) VALUES (1, 1, '[{run}]');
                     PRAGMA user_version = 4;"
                ),
            )
    }

    /// The computer watched as the user used it.
    fn watched() -> WindowSummary {
        WindowSummary {
            load: false,
            iterations_per_s: 0.0,
            ..window("watched")
        }
    }

    #[test]
    fn a_baseline_of_other_loads_is_none() {
        let (_dir, path) = old_database(&before_the_workload_version());
        let store = HistoryStore::open(&path).unwrap();
        assert_eq!(store.load_baseline().unwrap(), None);
        // The one that is measured instead is there, also when it is reopened.
        store.save_baseline(true, &[window("new")], NOW).unwrap();
        drop(store);
        let store = HistoryStore::open(&path).unwrap();
        let known = store.load_baseline().unwrap();
        assert_eq!(known, Some((true, vec![window("new")])));
        // Nor is one of any other version.
        store
            .conn
            .execute("UPDATE baseline SET workload_version = 3", [])
            .unwrap();
        assert_eq!(store.load_baseline().unwrap(), None);
    }

    /// Their speeds would stand beside those of the loads of now.
    #[test]
    fn runs_of_other_loads_are_no_windows_and_what_was_watched_is() {
        let (_dir, path) = old_database(&before_the_workload_version());
        let store = HistoryStore::open(&path).unwrap();
        assert_eq!(store.windows_since(0, 20).unwrap(), [watched()]);
        store.record_window(&window("new"), 3).unwrap();
        let seen = store.windows_since(0, 20).unwrap();
        assert_eq!(seen, [watched(), window("new")]);
        // One that is left out takes no place.
        assert_eq!(store.windows_since(0, 2).unwrap(), seen);
    }

    /// The pass itself stays, and so does what the value failed at.
    #[test]
    fn loads_of_another_version_are_not_on_record_for_a_pass() {
        let (_dir, path) = old_database(&before_the_workload_version());
        let store = HistoryStore::open(&path).unwrap();
        let of = |core| {
            let trials = store.trials().unwrap();
            let row = trials.into_iter().rfind(|t| t.knob == knob(core)).unwrap();
            (row.outcome, row.loads)
        };
        assert_eq!(of(1), (TrialOutcome::Passed, None));
        // Watched in use, with no load of the program.
        let none = PassedLoads::Finished(Vec::new());
        assert_eq!(of(2), (TrialOutcome::Passed, Some(none)));
        assert_eq!(of(3), (TrialOutcome::Mce, None));
        assert_eq!(store.failure_points().unwrap()[&knob(3)], [-5]);
        let again = TrialRecord {
            loads: Some(passed_loads()),
            ..trial(1, -5, TrialOutcome::Passed, NOW + 10)
        };
        store.record_trial(&again).unwrap();
        assert_eq!(of(1), (TrialOutcome::Passed, Some(passed_loads())));
    }

    /// What a value costs depends on the load: a loss of then neither stands
    /// for one of now nor bars the value. The row itself stays.
    #[test]
    fn a_loss_under_other_loads_is_no_figure_of_now() {
        use TrialOutcome::*;
        let store = store();
        for (at, (value, outcome, slowdown)) in [
            (90, Passed, Some(2)),
            (80, TooSlow, Some(12)),
            (70, TooSlow, Some(30)),
            (70, Mce, None),
        ]
        .into_iter()
        .enumerate()
        {
            let row = TrialRecord {
                knob: ppt(),
                measured: slowdown.map(measurement),
                ..trial(0, value, outcome, at as u64)
            };
            store.record_trial(&row).unwrap();
        }
        let shown = || -> Vec<_> {
            let rows = store.history_for_prompt(10, &present_factory()).unwrap();
            let rows = rows.into_iter();
            rows.map(|row| (row.value, row.outcome, row.measured.map(|m| m.slowdown_pct)))
                .collect()
        };
        let of_now = [
            (70, Mce, None),
            (70, TooSlow, Some(30)),
            (80, TooSlow, Some(12)),
            (90, Passed, Some(2)),
        ];
        assert_eq!(shown(), of_now);
        store
            .conn
            .execute("UPDATE trials SET workload_version = 1", [])
            .unwrap();
        // As if it had not been tried, but for the pass and the error.
        assert_eq!(shown(), [(70, Mce, None), (90, Passed, None)]);
        let trials = store.trials().unwrap();
        let outcomes: Vec<_> = trials.iter().map(|t| (t.value, t.outcome)).collect();
        assert_eq!(outcomes, [(90, Passed), (70, Mce)]);
        assert!(trials.iter().all(|t| t.measured.is_none()), "{trials:?}");
        // Nothing is gone from the database.
        let stored = store.stored_trials().unwrap().into_iter();
        let stored: Vec<_> = stored
            .map(|t| {
                let pct = t.trial.measured.map(|m| m.slowdown_pct);
                (t.trial.value, t.trial.outcome, pct)
            })
            .collect();
        let all = [
            (90, Passed, Some(2)),
            (80, TooSlow, Some(12)),
            (70, TooSlow, Some(30)),
            (70, Mce, None),
        ];
        assert_eq!(stored, all);
        assert_eq!(store.failure_points().unwrap()[&ppt()], [70]);
    }

    #[test]
    fn a_database_gets_the_workload_version_once() {
        for old in [None, Some(before_the_workload_version()), Some(old_v2())] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.db");
            if let Some(old) = &old {
                let made = Connection::open(&path).unwrap();
                made.execute_batch(old).unwrap();
            }
            for _ in 0..2 {
                let store = HistoryStore::open(&path).unwrap();
                assert_eq!(version(&store.conn), 4);
                for table in ["trials", "windows", "baseline"] {
                    let columns: i64 = store
                        .conn
                        .query_row(
                            "SELECT COUNT(*) FROM pragma_table_info(?1)
                             WHERE name = 'workload_version'",
                            [table],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(columns, 1, "{table}");
                }
            }
        }
    }

    /// Refusals that wait to be told; where `measured`, those among them that
    /// name what a value cost.
    fn refusals(measured: bool) -> Vec<Rejected> {
        let action = |reason| Rejected::Action {
            knob: ppt(),
            value: 65,
            reason,
        };
        let mut all = vec![action(RejectReason::AlreadyKept)];
        if measured {
            all.push(action(RejectReason::KnownTooSlow {
                at: 70,
                slowdown_pct: 12,
                accepted_pct: 3,
            }));
            all.push(Rejected::MarkDone {
                knob: ppt(),
                value: 80,
                reason: RejectReason::TooSlowForGoal {
                    slowdown_pct: 12,
                    accepted_pct: 3,
                },
            });
            all.push(Rejected::PlanRevision {
                issues: vec!["it costs 12 percent".into()],
            });
        }
        all.push(Rejected::MarkDone {
            knob: ppt(),
            value: 80,
            reason: RejectReason::NeverTried,
        });
        all
    }

    /// A session with every speed and finished run it can hold.
    fn session_with_speeds() -> Session {
        let reference = session().speed.reference.unwrap();
        let runs = FinishedRuns {
            boot: Some("boot-1".into()),
            state: BTreeMap::from([(knob(0), (0, -5))]),
            runs: vec![FinishedRun {
                kind: PatternKind::CpuAllCoreHeavy,
                cpu: None,
                period_ms: None,
                duration_ms: 60_000,
                iterations_per_s: 475.8,
            }],
        };
        let trial = |core| PendingTrial {
            changes: vec![KnobChange {
                knob: knob(core),
                value: -10,
            }],
            applied_ms: Some(5),
            applied_boot: Some("boot-1".into()),
            progress: Progress {
                done: runs.clone(),
                readings: Some(TrialReadings {
                    reference: reference.clone(),
                    all_core: None,
                    single_core: Some(7.5),
                }),
                measured: Some(measurement(2)),
                reached_mhz: Some(5_500),
                on_hardware: vec![TimeOn {
                    boot: Some("boot-1".into()),
                    from_ms: 1,
                    to_ms: Some(2),
                }],
            },
            ..session().trial.unwrap()
        };
        let reading = GainReading {
            iterations_per_s: 475.8,
            package_w: None,
            max_temp_c: None,
        };
        let half = GainReadings {
            all_core: reading,
            single_core: reading,
        };
        Session {
            trial: Some(trial(0)),
            load_trial: Some(trial(1)),
            held_trials: vec![trial(2)],
            deferred_trial: Some(trial(3)),
            co_recheck_runs: runs.clone(),
            pending_rejections: refusals(true),
            gain: GainState {
                of: BTreeMap::from([(knob(0), -5)]),
                result: Some(Gain {
                    factory: half,
                    kept: half,
                    core: 0,
                }),
                ..GainState::default()
            },
            ..session()
        }
    }

    #[test]
    fn a_session_of_the_loads_of_now_keeps_its_speeds() {
        let store = store();
        let full = session_with_speeds();
        store.save_session(&full).unwrap();
        assert_eq!(store.load_session().unwrap(), Some(full));
    }

    /// Only what says how fast something was, or that a run is done, is gone.
    /// What a crash or a late error is blamed on stays as it was stored.
    #[test]
    fn a_session_of_other_loads_keeps_no_speed_and_no_finished_run() {
        let store = store();
        let full = session_with_speeds();
        let mut json = serde_json::to_value(&full).unwrap();
        let fields = json.as_object_mut().unwrap();
        assert!(fields.remove("workload_version").is_some());
        let first = json.to_string();
        json["workload_version"] = (WORKLOAD_VERSION + 1).into();
        for stored in [first, json.to_string()] {
            store
                .conn
                .execute(
                    "INSERT OR REPLACE INTO session (key, json) VALUES (?1, ?2)",
                    [SESSION_KEY, &stored],
                )
                .unwrap();
            let loaded = store.load_session().unwrap().unwrap();
            let without = |trial: &PendingTrial| PendingTrial {
                progress: Progress {
                    on_hardware: trial.progress.on_hardware.clone(),
                    ..Progress::default()
                },
                ..trial.clone()
            };
            let expected = Session {
                trial: full.trial.as_ref().map(without),
                load_trial: full.load_trial.as_ref().map(without),
                held_trials: full.held_trials.iter().map(without).collect(),
                deferred_trial: full.deferred_trial.as_ref().map(without),
                co_recheck_runs: FinishedRuns::default(),
                // They were through with a test that is still due.
                co_recheck_done: Vec::new(),
                pending_rejections: refusals(false),
                speed: SpeedState {
                    reference: None,
                    half_reference: None,
                    ..full.speed.clone()
                },
                gain: GainState {
                    result: None,
                    ..full.gain.clone()
                },
                ..full.clone()
            };
            assert_eq!(loaded, expected);
            // It is one of the loads of now from here on.
            store.save_session(&loaded).unwrap();
            assert_eq!(store.load_session().unwrap(), Some(loaded));
        }
    }

    #[test]
    fn a_migration_that_fails_changes_nothing() {
        // The last step has no table to work on, after the earlier ones ran.
        let (before, rest) = OLD_V1.split_once("CREATE TABLE trials").unwrap();
        let (_, after) = rest.split_once("CREATE TABLE windows").unwrap();
        let after = after
            .split_once("INSERT INTO trials")
            .map(|(tables, _)| tables)
            .unwrap();
        let (_dir, path) = old_database(&format!(
            "{before}CREATE TABLE windows{after}PRAGMA user_version = 1;"
        ));

        assert!(matches!(
            HistoryStore::open(&path),
            Err(StoreError::Sqlite(_))
        ));

        let conn = Connection::open(&path).unwrap();
        assert_eq!(version(&conn), 1);
        let added: i64 = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM pragma_table_info('llm_calls')
                         WHERE name IN ('failure', 'http_status'))
                      + (SELECT COUNT(*) FROM sqlite_master WHERE name = 'qualifications')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(added, 0);
    }

    const NOW: u64 = 1_796_688_600_000;

    #[test]
    fn verdicts_are_kept_per_provider_and_model_and_the_latest_counts() {
        let store = store();
        assert!(!store.is_qualified("openrouter", "m").unwrap());
        assert_eq!(store.qualifications().unwrap(), []);

        store
            .record_qualification(
                "openrouter",
                "m",
                true,
                true,
                "all 3 situations passed",
                NOW,
            )
            .unwrap();
        assert!(store.is_qualified("openrouter", "m").unwrap());
        // Another model or another provider has not been examined.
        assert!(!store.is_qualified("openrouter", "n").unwrap());
        assert!(!store.is_qualified("groq", "m").unwrap());

        // An exam that was failed later takes the verdict back; one that was
        // passed after that gives it again.
        store
            .record_qualification(
                "openrouter",
                "m",
                false,
                true,
                "failed: retreat_after_mce",
                NOW + 1,
            )
            .unwrap();
        assert!(!store.is_qualified("openrouter", "m").unwrap());
        store
            .record_qualification(
                "openrouter",
                "m",
                true,
                true,
                "all 3 situations passed",
                NOW + 2,
            )
            .unwrap();
        assert!(store.is_qualified("openrouter", "m").unwrap());

        let all = store.qualifications().unwrap();
        let verdicts: Vec<_> = all.iter().map(|q| (q.at_ms, q.passed)).collect();
        assert_eq!(verdicts, [(NOW, true), (NOW + 1, false), (NOW + 2, true)]);
        assert_eq!(all[1].provider, "openrouter");
        assert_eq!(all[1].model, "m");
        assert_eq!(all[1].summary, "failed: retreat_after_mce");
    }

    #[test]
    fn a_session_saved_before_the_retry_flag_is_read_with_it_off() {
        let mut json = serde_json::to_value(session()).unwrap();
        json.as_object_mut().unwrap().remove("retry_exam");
        let old: Session = serde_json::from_value(json).unwrap();
        assert_eq!(old.retry_exam, None);
    }

    #[test]
    fn a_session_saved_before_idle_consultations_were_counted_loads_with_none() {
        let full = session();
        assert_eq!((full.idle_consults, full.last_look_ms), (3, DEC_8_NOON));
        let mut json = serde_json::to_value(&full).unwrap();
        let fields = json.as_object_mut().unwrap();
        for name in ["idle_consults", "last_look_ms"] {
            assert!(fields.remove(name).is_some(), "{name}");
        }
        let old: Session = serde_json::from_value(json).unwrap();
        assert_eq!(
            old,
            Session {
                idle_consults: 0,
                last_look_ms: 0,
                ..full
            }
        );
    }

    #[test]
    fn dropping_the_plan_starts_the_count_of_idle_consultations_again() {
        let mut session = session();
        assert_eq!(session.idle_consults, 3);
        session.drop_plan();
        assert_eq!(session.idle_consults, 0);
    }

    #[test]
    fn a_session_saved_before_trials_were_deferred_is_read_with_none() {
        let full = session();
        assert!(full.deferred_trial.is_some());
        let mut json = serde_json::to_value(&full).unwrap();
        assert!(
            json.as_object_mut()
                .unwrap()
                .remove("deferred_trial")
                .is_some()
        );
        let old: Session = serde_json::from_value(json).unwrap();
        assert_eq!(
            old,
            Session {
                deferred_trial: None,
                ..full
            }
        );
    }

    #[test]
    fn dropping_the_plan_drops_a_deferred_trial_too() {
        let mut session = session();
        assert!(session.deferred_trial.is_some());
        session.drop_plan();
        assert!(session.deferred_trial.is_none());
    }

    #[test]
    fn a_deferred_trial_saved_before_lacking_cores_existed_opens() {
        let full = session();
        let mut json = serde_json::to_value(&full).unwrap();
        let deferred = json["deferred_trial"].as_object_mut().unwrap();
        deferred.remove("lacking_cores");
        deferred.remove("lacking_whole");
        let old: Session = serde_json::from_value(json).unwrap();
        let parsed = old.deferred_trial.unwrap();
        assert_eq!(parsed.lacking_cores, None);
        assert_eq!(parsed.lacking_whole, None);
        assert_eq!(lacking_of(&parsed), vec![1]);
        assert!(!lacking_whole_of(&parsed));

        for (cores, whole) in [
            (Some(vec![1]), Some(true)),
            (Some(Vec::new()), Some(false)),
            (None, None),
        ] {
            let mut s = session();
            let t = s.deferred_trial.as_mut().unwrap();
            t.lacking_cores = cores.clone();
            t.lacking_whole = whole;
            let raw = serde_json::to_string(&s).unwrap();
            let back: Session = serde_json::from_str(&raw).unwrap();
            let back_t = back.deferred_trial.unwrap();
            assert_eq!(back_t.lacking_cores, cores);
            assert_eq!(back_t.lacking_whole, whole);
            assert_eq!(lacking_of(&back_t), cores.unwrap_or_else(|| vec![1]));
            assert_eq!(lacking_whole_of(&back_t), whole.unwrap_or(false));
        }
    }

    #[test]
    fn a_test_made_due_again_is_of_every_core() {
        let mut s = session();
        assert!(!s.co_recheck_done.is_empty());
        s.make_recheck_due();
        assert!(s.co_recheck && s.co_recheck_done.is_empty());
    }

    #[test]
    fn a_session_saved_before_step_backs_were_owed_is_read_with_none() {
        let mut json = serde_json::to_value(session()).unwrap();
        json.as_object_mut().unwrap().remove("owed_step_backs");
        let old: Session = serde_json::from_value(json).unwrap();
        assert!(old.owed_step_backs.is_empty());
    }

    #[test]
    fn a_session_saved_before_the_values_under_test_were_stored_loads() {
        let full = session();
        assert!(!full.co_recheck_kept.is_empty());
        let mut json = serde_json::to_value(&full).unwrap();
        let fields = json.as_object_mut().unwrap();
        // A missing list is an error unless the field has a default, which a
        // missing optional value would not show.
        for name in [
            "co_recheck_boot",
            "co_recheck_kept",
            "co_recheck_done",
            "co_recheck_absent",
        ] {
            assert!(fields.remove(name).is_some(), "{name}");
        }
        let old: Session = serde_json::from_value(json).unwrap();
        assert_eq!(old.co_recheck_boot, None);
        assert!(old.co_recheck_kept.is_empty());
        assert!(old.co_recheck_done.is_empty() && old.co_recheck_absent.is_empty());
        assert_eq!(
            old,
            Session {
                co_recheck_boot: None,
                co_recheck_kept: Vec::new(),
                co_recheck_done: Vec::new(),
                co_recheck_absent: Vec::new(),
                ..full
            }
        );
    }

    #[test]
    fn the_mark_of_an_attempt_that_was_stored_beside_the_trial_goes_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&dir.path().join("history.sqlite3")).unwrap();
        for running in [true, false] {
            let mut session = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
            let trial = PendingTrial {
                limit_trial: true,
                attempt: None,
                ..serde_json::from_value(serde_json::json!({
                    "changes": [], "done_after": [], "base": {}, "interruptions": 0,
                }))
                .unwrap()
            };
            match running {
                true => session.trial = Some(trial),
                false => session.load_trial = Some(trial),
            }
            session.candidate_cleanup = Some(CandidateCleanup {
                id: "c7".into(),
                failure_note: None,
            });
            session.limit_attempt_after = Some(7);
            store.save_session(&session).unwrap();
            let loaded = store.load_session().unwrap().unwrap();
            assert_eq!(loaded.limit_attempt_after, None);
            let trial = loaded.trial.or(loaded.load_trial).unwrap();
            let attempt = trial.attempt.unwrap();
            assert_eq!(attempt.after, 7);
            assert_eq!(attempt.candidate_id.as_deref(), Some("c7"));
        }
    }

    #[test]
    fn a_session_saved_before_the_kept_cores_were_noted_loads() {
        let full = session();
        let mut json = serde_json::to_value(&full).unwrap();
        let fields = json.as_object_mut().unwrap();
        for name in ["co_recheck_reopened", "co_seen", "co_seen_boot"] {
            assert!(fields.remove(name).is_some(), "{name}");
        }
        let old: Session = serde_json::from_value(json).unwrap();
        assert_eq!(
            old,
            Session {
                co_recheck_reopened: false,
                co_seen: Vec::new(),
                co_seen_boot: None,
                ..full
            }
        );
    }

    #[test]
    fn the_order_of_writing_decides_not_the_clock() {
        // Two processes write with their own clocks.
        let store = store();
        assert_eq!(store.verdict("groq", "m").unwrap(), Verdict::Unexamined);
        store
            .record_qualification(
                "groq",
                "m",
                true,
                true,
                "all 3 situations passed",
                NOW + 500,
            )
            .unwrap();
        store
            .record_qualification("groq", "m", false, true, "failed: retreat_after_mce", NOW)
            .unwrap();
        assert_eq!(store.verdict("groq", "m").unwrap(), Verdict::Failed);
        assert!(!store.is_qualified("groq", "m").unwrap());
        store
            .record_qualification(
                "groq",
                "m",
                true,
                true,
                "all 3 situations passed",
                NOW - 500,
            )
            .unwrap();
        assert_eq!(store.verdict("groq", "m").unwrap(), Verdict::Passed);
    }

    #[test]
    fn exam_calls_are_stored_with_their_purpose() {
        let store = store();
        let mut exam_call = call(Some(0.5));
        exam_call.purpose = aituner_ai::Purpose::Qualification;
        store.record_call("openrouter", &exam_call, NOW).unwrap();
        let purpose: String = store
            .conn
            .query_row("SELECT purpose FROM llm_calls", [], |row| row.get(0))
            .unwrap();
        assert_eq!(purpose, "qualification");
        assert_eq!(store.calls_on_day(NOW).unwrap(), 1);
    }

    #[test]
    fn old_session_without_limit_blame_or_gpu_brake_fields_loads() {
        let full = session();
        let mut json = serde_json::to_value(&full).unwrap();
        let fields = json.as_object_mut().unwrap();
        for name in [
            "limit_crash_streak",
            "limit_trials_stopped",
            "limit_failures",
            "gpu_power_return_failures",
            "speed",
        ] {
            assert!(fields.remove(name).is_some(), "{name}");
        }
        if let Some(owed) = fields["owed_step_backs"][0].as_object_mut() {
            owed.remove("target");
        }
        if let Some(trial) = fields["trial"].as_object_mut() {
            trial.remove("limit_trial");
            trial.remove("limit_kept");
            trial.remove("limit_factory");
            assert!(trial.remove("broken_attempts").is_some());
            assert!(trial.remove("not_run").is_some());
        }
        let old: Session = serde_json::from_value(json).unwrap();
        assert_eq!(old.limit_crash_streak, 0);
        assert!(!old.limit_trials_stopped);
        assert_eq!(old.limit_failures, 0);
        assert_eq!(old.gpu_power_return_failures, 0);
        assert_eq!(old.speed, SpeedState::default());
        assert_eq!(old.owed_step_backs[0].target, StepBackTarget::OneStep);
        let t = old.trial.unwrap();
        assert!(!t.limit_trial);
        assert!(t.limit_kept.is_empty());
        assert!(t.limit_factory.is_empty());
        assert_eq!(t.broken_attempts, 0);
        assert_eq!(t.not_run, NotRun::default());
        let not_run: NotRun = serde_json::from_str(r#"{"why":"refused"}"#).unwrap();
        assert!(!not_run.held && !not_run.told);
    }

    #[test]
    fn old_session_without_finished_runs_loads() {
        let mut full = session();
        full.load_trial = full.trial.clone();
        let mut json = serde_json::to_value(&full).unwrap();
        let fields = json.as_object_mut().unwrap();
        for name in [
            "co_recheck_runs",
            "co_recheck_hold",
            "returns_asked",
            "returns_told",
            "untried",
            "unclean_start_id",
            "outdated_plan_of",
            "stopped_crash",
            "running_in",
            "heard_in",
            "tried_co",
            "unsaved_calls",
            "slot_held",
            "retest_first",
            "loading",
            "load_deaths",
            "finish_asked",
            "told_reports",
            "baseline_deaths",
            "baseline_repeats",
        ] {
            assert!(fields.remove(name).is_some(), "{name}");
        }
        let speed = fields["speed"].as_object_mut().unwrap();
        assert!(speed.remove("half_reference").is_some());
        for trial in ["trial", "load_trial"] {
            let trial = fields[trial].as_object_mut().unwrap();
            assert!(trial.remove("progress").is_some());
            assert!(trial.remove("returns").is_some());
        }
        let old: Session = serde_json::from_value(json).unwrap();
        assert_eq!(old.co_recheck_runs, FinishedRuns::default());
        assert!(!old.returns_asked);
        assert!(old.returns_told.is_empty());
        assert_eq!(old.untried, Untried::default());
        assert_eq!(old.unclean_start_id, None);
        assert_eq!(old.outdated_plan_of, None);
        assert_eq!(old.stopped_crash, None);
        assert_eq!(old.running_in, None);
        assert_eq!(old.heard_in, None);
        assert!(old.tried_co.is_empty());
        assert!(old.unsaved_calls.is_empty());
        assert!(!old.slot_held);
        assert!(!old.retest_first);
        assert_eq!(old.loading, None);
        assert!(old.load_deaths.is_empty() && old.told_reports.is_empty());
        assert_eq!(old.baseline_deaths, 0);
        assert_eq!(old.baseline_repeats, Repeats::default());
        let tries: LoadDeaths = serde_json::from_str(r#"{"changes":[],"deaths":1}"#).unwrap();
        assert_eq!(tries.repeats, Repeats::default());
        assert!(!old.co_recheck_hold.holds(0));
        assert_eq!(old.speed.half_reference, None);
        for trial in [old.trial.unwrap(), old.load_trial.unwrap()] {
            assert_eq!(trial.progress, Progress::default());
            assert_eq!(trial.returns, Returns::default());
        }
    }

    #[test]
    fn a_load_that_ends_without_a_result_waits_longer_each_time() {
        let mut repeats = Repeats::default();
        assert_eq!(repeats.left_ms(5, 30_000), 0);
        let mut pauses = Vec::new();
        let mut told = Vec::new();
        for time in 1..=12 {
            told.extend(repeats.note(1000).then_some(time));
            pauses.push(repeats.left_ms(1000, 30_000) / 30_000);
        }
        // In units of the first pause of half a minute, up to six hours.
        assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 720, 720]);
        assert_eq!(told, [6], "told once");
        // Time passes, and the clock may be set back.
        assert_eq!(repeats.left_ms(2000, 30_000), 720 * 30_000 - 1000);
        assert_eq!(repeats.left_ms(999, 30_000), 0);
        repeats.since_ms = None;
        assert_eq!(repeats.left_ms(1000, 30_000), 0);
    }

    /// Each overheat is told by itself, and waits like any other end.
    #[test]
    fn a_load_that_overheats_waits_longer_each_time_too() {
        let mut repeats = Repeats::default();
        let mut pauses = Vec::new();
        for _ in 1..=7 {
            repeats.note_overheat(1000);
            pauses.push(repeats.left_ms(1000, 30_000) / 30_000);
        }
        assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 64]);
        assert_eq!((repeats.hot, repeats.told), (true, false));
        // The last end says what it waits for. One without a word is news.
        assert!(repeats.note(1000));
        assert!(!repeats.hot);
        // A session of the previous version has no word of heat.
        let old = r#"{"times":2,"since_ms":5,"told":true}"#;
        let old: Repeats = serde_json::from_str(old).unwrap();
        assert_eq!((old.times, old.told, old.hot), (2, true, false));
    }

    /// Progress over a trial with one finished run, in boot `a`.
    fn progress_in(state: &KnobValues) -> Progress {
        let mut progress = Progress::default();
        progress.hold_to(Some("a"), state);
        progress.done.add(&a_run(1), 5.0);
        progress
    }

    fn knob_state(values: &[(&str, i32)]) -> KnobValues {
        let entry = |&(id, lkg): &(&str, i32)| (id.parse().unwrap(), (300, lkg));
        values.iter().map(entry).collect()
    }

    #[test]
    fn a_gpu_knob_that_comes_and_goes_leaves_the_finished_runs() {
        let with = |gpu| knob_state(&[("cpu.ppt_w", 200), ("gpu.power_limit_w", gpu)]);
        let without = knob_state(&[("cpu.ppt_w", 200)]);
        for first in [with(250), without.clone()] {
            let mut progress = progress_in(&first);
            for now in [&without, &with(250), &without, &with(250)] {
                progress.hold_to(Some("a"), now);
                assert_eq!(progress.done.runs.len(), 1, "{first:?} {now:?}");
            }
            // It is another value of it that voids them, also after a while.
            progress.hold_to(Some("a"), &without);
            progress.hold_to(Some("a"), &with(240));
            assert!(progress.done.runs.is_empty(), "{first:?}");
        }
    }

    #[test]
    fn a_cpu_or_fan_knob_that_goes_away_voids_the_finished_runs() {
        for gone in ["cpu.tdc_a", "fan.cpu.point1"] {
            let mut progress = progress_in(&knob_state(&[("cpu.ppt_w", 200), (gone, 100)]));
            progress.hold_to(Some("a"), &knob_state(&[("cpu.ppt_w", 200)]));
            assert!(progress.done.runs.is_empty(), "{gone}");
        }
    }

    #[test]
    fn a_held_retest_waits_a_day_and_no_longer_when_the_clock_goes_back() {
        let hold = RetestHold {
            since_ms: Some(1000),
            told: true,
            ..RetestHold::default()
        };
        assert!(hold.holds(1000) && hold.holds(999 + RETEST_HOLD_MS));
        assert!(!hold.holds(1000 + RETEST_HOLD_MS) && !hold.holds(999));
        assert!(!RetestHold::default().holds(1000));
    }

    #[test]
    fn a_retest_that_the_same_ends_again_waits_longer_up_to_a_bound() {
        let mut hold = RetestHold {
            since_ms: Some(0),
            ..RetestHold::default()
        };
        let trip = [RetestTrouble::Overheated];
        let waits = |hold: &RetestHold| (1..9).find(|days| !hold.holds(days * RETEST_HOLD_MS));
        assert!(hold.note(&trip));
        assert_eq!(waits(&hold), Some(1));
        for days in [2, 4, 4] {
            assert!(!hold.note(&trip));
            assert_eq!(waits(&hold), Some(days));
        }
        let mismatch = RetestTrouble::ComputeMismatch { core: None };
        assert!(hold.note(&[RetestTrouble::Overheated, mismatch]));
        assert_eq!(waits(&hold), Some(1));
    }

    #[test]
    fn what_was_told_of_a_retest_holds_for_the_values_it_was_seen_with() {
        // As earlier versions stored it.
        let troubles = r#""troubles":["compute_mismatch",{"logged":{"kind":"mce"}}]"#;
        let json = format!(r#"{{"since_ms":1000,"told":true,{troubles}}}"#);
        let mut hold: RetestHold = serde_json::from_str(&json).unwrap();
        hold.hold_to(&knob_state(&[("cpu.ppt_w", 200)]));
        assert!(hold.told);
        hold.hold_to(&knob_state(&[
            ("cpu.ppt_w", 200),
            ("gpu.power_limit_w", 250),
        ]));
        assert!(hold.told);
        (hold.deaths, hold.furthest) = (2, 5);
        hold.hold_to(&knob_state(&[("cpu.ppt_w", 190)]));
        assert!(!hold.told && hold.since_ms == Some(1000));
        // What ends the program may do so under other values too.
        assert_eq!((hold.deaths, hold.furthest), (2, 5));
    }

    fn a_run(cpu: u32) -> BenchRun {
        BenchRun {
            phase_id: "p1".into(),
            kind: PatternKind::CpuTransitions,
            cpu: Some(cpu),
            period_ms: Some(500),
            duration: Duration::from_secs(60),
            sampling: Duration::from_secs(1),
            metrics: Vec::new(),
            load: true,
        }
    }

    #[test]
    fn a_finished_run_stands_for_one_identical_run() {
        let mut done = FinishedRuns::default();
        done.add(&a_run(1), 5.0);
        let other = |change: fn(&mut BenchRun)| {
            let mut run = a_run(1);
            change(&mut run);
            run
        };
        let others = vec![
            a_run(2),
            other(|r| r.kind = PatternKind::CpuSingleCoreLight),
            other(|r| r.period_ms = Some(400)),
            other(|r| r.duration = Duration::from_secs(61)),
            // The plan has the same run twice.
            a_run(1),
        ];
        let all = [vec![a_run(1)], others.clone()].concat();
        assert_eq!(done.left_of(all, |run| run), others);
    }

    #[test]
    fn finished_runs_hold_for_their_boot_and_values_only() {
        let state = |factory, kept| KnobValues::from([(knob(0), (factory, kept))]);
        let done = FinishedRuns {
            boot: Some("a".into()),
            state: state(0, -5),
            runs: Vec::new(),
        };
        assert!(done.holds_for(Some("a"), &state(0, -5)));
        assert!(!done.holds_for(Some("b"), &state(0, -5)));
        assert!(!done.holds_for(None, &state(0, -5)));
        assert!(!done.holds_for(Some("a"), &state(1, -5)));
        assert!(!done.holds_for(Some("a"), &state(0, -6)));
        let mut offered = state(0, -5);
        offered.insert(knob(1), (0, 0));
        assert!(!done.holds_for(Some("a"), &offered));
        let unknown = FinishedRuns::default();
        assert!(!unknown.holds_for(None, &KnobValues::new()));
    }
}
