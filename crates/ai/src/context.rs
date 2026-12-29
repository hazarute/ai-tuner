//! What the model is told: summaries only.
//!
//! Everything here is sent to a third party, so no type may hold raw samples,
//! kernel log text, host or user names, hardware identifiers or error
//! messages from the system.

use std::collections::BTreeMap;

use aituner_schema::{
    ApiError, CoolingEmergency, EventKind, Goal, KernelErrorKind, KnobChange, KnobId, KnobState,
    MetricId, PatternKind, Phase, RevertReason, TestMode,
};
use serde::{Deserialize, Serialize};

use crate::check::Rejected;

/// Statistics of one metric over a window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricSummary {
    pub metric: MetricId,
    pub min: f64,
    pub avg: f64,
    pub max: f64,
    pub p95: f64,
}

/// A hardware error without the log line it was read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelErrorBrief {
    #[serde(flatten)]
    pub kind: KernelErrorKind,
    pub cpu: Option<u32>,
}

/// Busy minutes measured on one physical core during an observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreBusy {
    pub core: u32,
    pub minutes: u32,
}

/// What one run of a load pattern showed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub phase_id: String,
    pub pattern: PatternKind,
    pub cpu: Option<u32>,
    pub minutes: u32,
    pub load: bool,
    /// Minutes of the observation in which the computer was in use: `None`
    /// for a window with a load, and where use cannot be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_minutes: Option<u32>,
    /// Busy minutes per tuned physical core during an observation; empty for
    /// a window with a load or where per-core use cannot be told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub core_busy_minutes: Vec<CoreBusy>,
    pub metrics: Vec<MetricSummary>,
    pub iterations_per_s: f64,
    pub mismatches: u64,
    /// The load itself crashed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub load_crashed: bool,
    pub kernel_errors: Vec<KernelErrorBrief>,
}

/// What a window tells that is no run of a load: the computer watched as the
/// user used it. It has no pattern, no iterations and no load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationBrief {
    pub phase_id: String,
    /// What was watched, which is always the computer in normal use.
    pub observation: ObservationKind,
    pub minutes: u32,
    /// Minutes of it in which the computer was in use; absent where that
    /// cannot be told, which is not the same as none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_minutes: Option<u32>,
    /// Busy minutes per tuned physical core; absent where that cannot be told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub core_busy_minutes: Vec<CoreBusy>,
    pub metrics: Vec<MetricSummary>,
    pub kernel_errors: Vec<KernelErrorBrief>,
}

/// What an observation watched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationKind {
    NormalUse,
}

/// How a window is told to the model: as the run of a load, in the shape it
/// is stored in, or as an observation of normal use. Only figures go out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WindowBrief {
    Observation(ObservationBrief),
    Load(WindowSummary),
}

impl From<&WindowSummary> for WindowBrief {
    fn from(window: &WindowSummary) -> Self {
        if window.load {
            return WindowBrief::Load(window.clone());
        }
        WindowBrief::Observation(ObservationBrief {
            phase_id: window.phase_id.clone(),
            observation: ObservationKind::NormalUse,
            minutes: window.minutes,
            busy_minutes: window.busy_minutes,
            core_busy_minutes: window.core_busy_minutes.clone(),
            metrics: window.metrics.clone(),
            kernel_errors: window.kernel_errors.clone(),
        })
    }
}

/// How the test of one knob value ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcome {
    Passed,
    Mce,
    NvidiaXid,
    ComputeMismatch,
    /// The load crashed and the computer went on.
    LoadCrashed,
    Crashed,
    Thermal,
    Rejected,
    Interrupted,
    SteppedBack,
    /// A cooling value that was in effect when a temperature limit tripped.
    Overheated,
    /// Not tested for lack of use: in normal use the computer was not used
    /// enough while the value was on, so there is no evidence for or against
    /// it. It is no failure; the value may be proposed again.
    Untested,
    /// Slower than accepted; stability not fully tested. It is no failure.
    TooSlow,
}

/// One tried knob value and its result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialRecord {
    pub goal: Goal,
    pub knob: KnobId,
    pub value: i32,
    pub outcome: TrialOutcome,
    pub at_unix_ms: u64,
    /// What the value cost, where that was measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured: Option<Measured>,
    /// The loads that a curve optimizer value finished before it passed. A row
    /// of an earlier version has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loads: Option<PassedLoads>,
}

/// What is on record of the loads that a passed value finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PassedLoads {
    /// Every load the program ran on that core; none where the value was only
    /// watched while the computer was used.
    Finished(Vec<FinishedLoad>),
    /// The value passed, and which loads it finished is not on record. This is
    /// said to the model; the history has nothing for it.
    NotOnRecord(NotOnRecord),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotOnRecord {
    Unknown,
}

/// A load that ran to its end without an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedLoad {
    pub kind: PatternKind,
    /// Of load and rest by turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_ms: Option<u64>,
    pub minutes: u32,
}

/// What the kept curve optimizer values changed against the same loads with
/// these values at factory and everything else as it is kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeptGain {
    /// Under a heavy load on all cores.
    pub all_core: LoadGain,
    /// Under a light load on `core` alone.
    pub single_core: LoadGain,
    pub core: u32,
}

/// What it changed under one load: kept minus factory.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoadGain {
    pub speed_pct: Difference,
    /// Of the average power.
    pub package_w: Difference,
    /// Of the highest temperature.
    pub max_temp_c: Difference,
}

/// A measured difference, or why there is no figure for it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Difference {
    Of(f64),
    Not(NoDifference),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoDifference {
    /// It is too small to be told from chance.
    BelowMeasurable,
    /// The computer showed no such reading.
    NotMeasured,
}

/// The performance measured for a trial, and what it was measured under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measured {
    /// Loss against the reference in whole percent, rounded up; negative if
    /// faster.
    pub slowdown_pct: i32,
    pub accepted_pct: u32,
    /// All limit knobs during the measurement. What goes to the model has
    /// only those off factory, of these and of `co`, and no `factory`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limits: BTreeMap<KnobId, i32>,
    /// All curve optimizer knobs during the measurement.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub co: BTreeMap<KnobId, i32>,
    /// The factory values of both.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub factory: BTreeMap<KnobId, i32>,
    pub package_w: Option<i32>,
    pub max_temp_c: Option<i32>,
}

impl Measured {
    /// Whether the factory values of the limit and curve optimizer knobs are
    /// still those the measurement was taken with.
    pub fn is_valid_for(&self, factory: &BTreeMap<KnobId, i32>) -> bool {
        self.factory == *factory
    }

    /// What the model needs of it: the values that were off factory. The
    /// factory values themselves are in the knobs.
    pub fn brief(mut self) -> Self {
        let factory = std::mem::take(&mut self.factory);
        for values in [&mut self.limits, &mut self.co] {
            values.retain(|knob, value| factory.get(knob) != Some(value));
        }
        self
    }
}

/// An [`EventKind`] without the fields that must not leave the machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventBrief {
    CandidateApplied {
        values: BTreeMap<KnobId, i32>,
    },
    CandidatePromoted {
        values: BTreeMap<KnobId, i32>,
    },
    CandidateReverted {
        reason: RevertReason,
    },
    CandidateCrashed {
        values: BTreeMap<KnobId, i32>,
    },
    CandidateDiscardedOnShutdown,
    ReadbackMismatch {
        knob: KnobId,
        wrote: i32,
        read: i32,
    },
    RevertFailed,
    ThermalTrip {
        metric: MetricId,
        value_c: f64,
        limit_c: f64,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        cooling: BTreeMap<KnobId, Vec<i32>>,
    },
    HeartbeatLost,
    FactoryReset,
    GoalChanged {
        from: Option<Goal>,
        to: Goal,
    },
    LimitsSnappedToFactory {
        knobs: Vec<KnobId>,
    },
    BootLoopGuardTripped,
    GuardAcknowledged,
    HardwareChanged,
    StateCorrupt,
    StateForOtherHardware {
        file: String,
    },
    /// Only the error code; messages stay on the machine.
    ChangeRejected {
        code: String,
    },
    KernelErrorsInPreviousBoot {
        mce: u32,
        nvidia_xid: u32,
    },
    UncleanBootAtLkg {
        lkg_is_factory: bool,
    },
    FactoryOutOfRange {
        knob: KnobId,
        factory: i32,
        min: i32,
        max: i32,
    },
    LkgOutOfRange {
        knob: KnobId,
        lkg: i32,
    },
    RestartNeeded {
        reason: String,
    },
    BiosLimitLowered {
        knob: KnobId,
        factory: i32,
        now: i32,
    },
    SavedValuesNotOffered {
        knobs: Vec<KnobId>,
    },
    CoolingRestored {
        knobs: Vec<KnobId>,
        emergency: CoolingEmergency,
        without_consent: bool,
    },
}

impl From<&EventKind> for EventBrief {
    fn from(event: &EventKind) -> Self {
        match event {
            EventKind::CandidateApplied { values } => Self::CandidateApplied {
                values: values.clone(),
            },
            EventKind::CandidatePromoted { values } => Self::CandidatePromoted {
                values: values.clone(),
            },
            EventKind::CandidateReverted { reason } => Self::CandidateReverted { reason: *reason },
            EventKind::CandidateCrashed { values } => Self::CandidateCrashed {
                values: values.clone(),
            },
            EventKind::CandidateDiscardedOnShutdown => Self::CandidateDiscardedOnShutdown,
            EventKind::ReadbackMismatch { knob, wrote, read } => Self::ReadbackMismatch {
                knob: knob.clone(),
                wrote: *wrote,
                read: *read,
            },
            EventKind::RevertFailed { message: _ } => Self::RevertFailed,
            EventKind::ThermalTrip {
                metric,
                value_c,
                limit_c,
                cooling,
            } => Self::ThermalTrip {
                metric: metric.clone(),
                value_c: *value_c,
                limit_c: *limit_c,
                cooling: cooling.clone(),
            },
            EventKind::HeartbeatLost => Self::HeartbeatLost,
            EventKind::FactoryReset => Self::FactoryReset,
            EventKind::GoalChanged { from, to } => Self::GoalChanged {
                from: *from,
                to: *to,
            },
            EventKind::LimitsSnappedToFactory { knobs } => Self::LimitsSnappedToFactory {
                knobs: knobs.clone(),
            },
            EventKind::BootLoopGuardTripped => Self::BootLoopGuardTripped,
            EventKind::GuardAcknowledged => Self::GuardAcknowledged,
            EventKind::HardwareChanged {
                expected: _,
                found: _,
            } => Self::HardwareChanged,
            EventKind::StateCorrupt { file: _ } => Self::StateCorrupt,
            EventKind::StateForOtherHardware { file } => {
                Self::StateForOtherHardware { file: file.clone() }
            }
            EventKind::ChangeRejected { error } => Self::ChangeRejected {
                code: error_code(error).to_string(),
            },
            EventKind::KernelErrorsInPreviousBoot {
                mce,
                nvidia_xid,
                samples: _,
            } => Self::KernelErrorsInPreviousBoot {
                mce: *mce,
                nvidia_xid: *nvidia_xid,
            },
            EventKind::UncleanBootAtLkg { lkg_is_factory } => Self::UncleanBootAtLkg {
                lkg_is_factory: *lkg_is_factory,
            },
            EventKind::FactoryOutOfRange {
                knob,
                factory,
                min,
                max,
            } => Self::FactoryOutOfRange {
                knob: knob.clone(),
                factory: *factory,
                min: *min,
                max: *max,
            },
            EventKind::LkgOutOfRange { knob, lkg } => Self::LkgOutOfRange {
                knob: knob.clone(),
                lkg: *lkg,
            },
            EventKind::RestartNeeded { reason } => Self::RestartNeeded {
                reason: reason.clone(),
            },
            EventKind::BiosLimitLowered { knob, factory, now } => Self::BiosLimitLowered {
                knob: knob.clone(),
                factory: *factory,
                now: *now,
            },
            EventKind::SavedValuesNotOffered { knobs } => Self::SavedValuesNotOffered {
                knobs: knobs.clone(),
            },
            EventKind::CoolingRestored {
                knobs,
                emergency,
                without_consent,
            } => Self::CoolingRestored {
                knobs: knobs.clone(),
                emergency: *emergency,
                without_consent: *without_consent,
            },
        }
    }
}

/// The wire name of an error, without any of its data.
fn error_code(error: &ApiError) -> &'static str {
    match error {
        ApiError::UnknownKnob { .. } => "unknown_knob",
        ApiError::DuplicateKnob { .. } => "duplicate_knob",
        ApiError::KnobRejected { .. } => "knob_rejected",
        ApiError::NoGoal => "no_goal",
        ApiError::Stopped => "stopped",
        ApiError::MonitorOnly => "monitor_only",
        ApiError::GuardTripped => "guard_tripped",
        ApiError::GuardNotTripped => "guard_not_tripped",
        ApiError::EmptyChange => "empty_change",
        ApiError::StateChanged => "state_changed",
        ApiError::NoCandidate => "no_candidate",
        ApiError::ReadbackMismatch { .. } => "readback_mismatch",
        ApiError::Hardware { .. } => "hardware",
        ApiError::Malformed { .. } => "malformed",
        ApiError::VersionMismatch { .. } => "version_mismatch",
        ApiError::LineTooLong { .. } => "line_too_long",
        ApiError::Platform { .. } => "platform",
        ApiError::Sleeping => "sleeping",
        ApiError::ConsentRequired => "consent_required",
    }
}

/// What the model gets when asked for a tuning plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanContext {
    pub goal: Goal,
    pub test_mode: TestMode,
    pub cpu_cores: u32,
    pub has_gpu: bool,
    pub knobs: Vec<KnobState>,
    pub baseline: Vec<WindowBrief>,
    pub baseline_at_factory: bool,
    /// The baseline is missing because its load kept ending the program.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub baseline_ends_program: bool,
    /// The baseline is missing because it could not be measured.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub baseline_failed: bool,
    pub history: Vec<TrialRecord>,
    pub reasons: Vec<ConsultReason>,
    pub events: Vec<EventBrief>,
    /// Only selects the rules of the system prompt, so it is not sent.
    #[serde(skip)]
    pub real_hardware: bool,
}

/// Why the model is being consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsultReason {
    PhaseStart,
    TrialPassed,
    Scheduled,
    ErrorEvent,
    Crash,
    Thermal,
    GoalChanged,
    Monitoring,
    Rejected,
    Interrupted,
    TrialTooSlow,
}

/// What the model gets when asked for the next decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsultContext {
    pub goal: Goal,
    pub test_mode: TestMode,
    /// Processor core count used when checking a `plan_revision`.
    #[serde(default)]
    pub cpu_cores: u32,
    /// `None` while monitoring.
    pub phase: Option<Phase>,
    pub monitoring: bool,
    pub reasons: Vec<ConsultReason>,
    pub knobs: Vec<KnobState>,
    /// Knobs a decision may name: those of the phase, or all knobs of the
    /// plan while monitoring.
    pub allowed_knobs: Vec<KnobId>,
    /// Knobs already finished in the phase; empty while monitoring.
    pub done_knobs: Vec<KnobId>,
    pub windows: Vec<WindowBrief>,
    pub events: Vec<EventBrief>,
    pub history: Vec<TrialRecord>,
    pub rejections: Vec<Rejected>,
    /// The values of a trial that was put off for lack of use and has not
    /// been tried again yet. Empty (and not sent) when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_trial: Vec<KnobChange>,
    /// The values of a limit trial that waits to be run; it has not failed.
    /// Empty (and not sent) when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_trial: Vec<KnobChange>,
    /// The loss in percent that the waiting limit trial may cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_trial_max_slowdown_pct: Option<u32>,
    /// What kept the last attempt to run the waiting limit trial from being
    /// carried out, for as long as none was since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_trial_not_run: Option<NotRunReason>,
    /// How the user's returns keep the waiting limit trial from a test of its
    /// phase. Not sent while they do not, or once it was told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_trial_returns: Option<WaitingTrialReturns>,
    /// The same of another trial that is tested while the user is away. Sent
    /// with every consultation as long as they do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_trial_returns: Option<IdleTrialReturns>,
    /// The values of such a trial that waits for a due re-test of the kept
    /// values. Empty (and not sent) when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trial_after_retest: Vec<KnobChange>,
    /// What is refused whatever its value. Not sent where nothing is.
    #[serde(flatten)]
    pub stopped: Stopped,
    /// What the kept curve optimizer values changed. Not sent until it was
    /// measured for the values that are kept now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_gain: Option<KeptGain>,
    pub minutes_since_last_consult: u32,
    /// Only selects the rules of the system prompt, so it is not sent.
    #[serde(skip)]
    pub real_hardware: bool,
    /// Whether a waiting deferred trial will be tested automatically while
    /// idle; only selects the system prompt text, so it is not sent.
    #[serde(skip)]
    pub deferred_idle_test: DeferredIdleTest,
}

/// What is refused on real hardware until the user starts again, or for longer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stopped {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub limit_trials_stopped: bool,
    /// The clock did not rise with the last step.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub boost_raises_stopped: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gpu_power_raises_stopped: bool,
    /// Trials whose load ended the program each time.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_trials: Vec<Vec<KnobChange>>,
}

/// Returns of the user in a row that each cut the same run of a trial, with no
/// test run finished since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingTrialReturns {
    pub in_a_row: u32,
    /// The longest undisturbed time among them, in whole minutes.
    pub longest_minutes: u32,
    /// The undisturbed time that the run needs.
    #[serde(default)]
    pub needed_minutes: u32,
}

/// [`WaitingTrialReturns`] of a trial that is no limit trial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleTrialReturns {
    pub values: Vec<KnobChange>,
    #[serde(flatten)]
    pub returns: WaitingTrialReturns,
}

/// What kept a trial from being run. It says nothing about its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotRunReason {
    /// The service did not take the values.
    Refused,
    /// The service took the values back while they were tested.
    TakenBack,
    /// The load could not be run.
    LoadFailed,
    /// The log of hardware errors could not be read.
    LogUnreadable,
    /// The program could not save its own state.
    NotSaved,
    /// The runs went well and the service did not keep the values.
    NotKept,
    /// The plan has no test for the values.
    NoTest,
    /// The computer failed at factory values, while the speed the values are
    /// compared with was measured. Nothing of the trial was on then.
    FailedAtFactory,
    /// The service was asked to take the values and did not answer.
    NoAnswer,
    /// The model that proposed the values failed its exam.
    ExamFailed,
    /// A hardware error was logged while the trial waited.
    ErrorLogged,
    /// The computer crashed or lost power while the trial waited.
    ComputerCrashed,
}

/// Whether a waiting deferred trial will be tested automatically while idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeferredIdleTest {
    /// No idle gate is available on this system.
    #[default]
    NoIdleGate,
    /// An idle gate is available and the trial qualifies for automatic idle testing.
    WillTestWhileIdle,
    /// An idle gate is available, but this trial does not qualify for automatic idle testing.
    NotEligible,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn knob() -> KnobId {
        KnobId::try_from("cpu.co.core0").unwrap()
    }

    fn brief(event: EventKind) -> Value {
        serde_json::to_value(EventBrief::from(&event)).unwrap()
    }

    #[test]
    fn a_measurement_is_valid_only_under_the_factory_values_it_was_taken_with() {
        let ppt = KnobId::try_from("cpu.ppt_w").unwrap();
        let factory = BTreeMap::from([(ppt.clone(), 162), (knob(), 0)]);
        let measured = Measured {
            slowdown_pct: 2,
            accepted_pct: 3,
            limits: BTreeMap::from([(ppt.clone(), 120)]),
            co: BTreeMap::from([(knob(), -10)]),
            factory: factory.clone(),
            package_w: None,
            max_temp_c: None,
        };
        assert!(measured.is_valid_for(&factory));
        let mut changed = factory.clone();
        changed.insert(ppt.clone(), 142);
        assert!(!measured.is_valid_for(&changed));
        let mut fewer = factory.clone();
        fewer.remove(&ppt);
        assert!(!measured.is_valid_for(&fewer));
    }

    #[test]
    fn a_trial_record_saved_before_measurements_loads_without_one() {
        let record: TrialRecord = serde_json::from_value(json!({
            "goal": "cool_quiet",
            "knob": "cpu.co.core0",
            "value": -5,
            "outcome": "passed",
            "at_unix_ms": 1
        }))
        .unwrap();
        assert_eq!(record.measured, None);
        // And the model is not sent an empty field.
        let value = serde_json::to_value(&record).unwrap();
        assert!(value.get("measured").is_none(), "{value}");
    }

    #[test]
    fn consult_context_without_cpu_cores_defaults_to_zero() {
        let value = json!({
            "goal": "cool_quiet",
            "test_mode": "normal_use",
            "phase": null,
            "monitoring": true,
            "reasons": ["scheduled"],
            "knobs": [],
            "allowed_knobs": [],
            "done_knobs": [],
            "windows": [],
            "events": [],
            "history": [],
            "rejections": [],
            "minutes_since_last_consult": 5
        });
        let ctx: ConsultContext = serde_json::from_value(value).unwrap();
        assert_eq!(ctx.cpu_cores, 0);
    }

    #[test]
    fn private_fields_are_dropped_from_events() {
        assert_eq!(
            brief(EventKind::KernelErrorsInPreviousBoot {
                mce: 2,
                nvidia_xid: 1,
                samples: vec!["line".into()],
            }),
            json!({"type": "kernel_errors_in_previous_boot", "mce": 2, "nvidia_xid": 1})
        );
        assert_eq!(
            brief(EventKind::HardwareChanged {
                expected: "a".into(),
                found: "b".into(),
            }),
            json!({"type": "hardware_changed"})
        );
        assert_eq!(
            brief(EventKind::RevertFailed {
                message: "m".into()
            }),
            json!({"type": "revert_failed"})
        );
        assert_eq!(
            brief(EventKind::StateCorrupt { file: "f".into() }),
            json!({"type": "state_corrupt"})
        );
        assert_eq!(
            brief(EventKind::ChangeRejected {
                error: ApiError::hardware("m"),
            }),
            json!({"type": "change_rejected", "code": "hardware"})
        );
    }

    #[test]
    fn other_events_are_copied_unchanged() {
        let values = BTreeMap::from([(knob(), -5)]);
        let metric = MetricId::try_from("cpu.temp_c").unwrap();
        for event in [
            EventKind::CandidateApplied {
                values: values.clone(),
            },
            EventKind::CandidatePromoted {
                values: values.clone(),
            },
            EventKind::CandidateReverted {
                reason: RevertReason::Thermal,
            },
            EventKind::CandidateCrashed { values },
            EventKind::CandidateDiscardedOnShutdown,
            EventKind::ReadbackMismatch {
                knob: knob(),
                wrote: -5,
                read: 0,
            },
            EventKind::ThermalTrip {
                metric: metric.clone(),
                value_c: 96.0,
                limit_c: 95.0,
                cooling: BTreeMap::new(),
            },
            EventKind::ThermalTrip {
                metric,
                value_c: 98.0,
                limit_c: 97.0,
                cooling: BTreeMap::from([(knob(), vec![100, 120])]),
            },
            EventKind::HeartbeatLost,
            EventKind::FactoryReset,
            EventKind::GoalChanged {
                from: None,
                to: Goal::CoolQuiet,
            },
            EventKind::LimitsSnappedToFactory {
                knobs: vec![knob()],
            },
            EventKind::BootLoopGuardTripped,
            EventKind::GuardAcknowledged,
            EventKind::UncleanBootAtLkg {
                lkg_is_factory: true,
            },
            EventKind::FactoryOutOfRange {
                knob: knob(),
                factory: -45,
                min: -40,
                max: 10,
            },
            EventKind::LkgOutOfRange {
                knob: knob(),
                lkg: -45,
            },
            EventKind::RestartNeeded {
                reason: "factory unknown after a write this boot".into(),
            },
            EventKind::BiosLimitLowered {
                knob: knob(),
                factory: 1000,
                now: 200,
            },
            EventKind::StateForOtherHardware {
                file: "failures.json".into(),
            },
            EventKind::SavedValuesNotOffered {
                knobs: vec![knob()],
            },
            EventKind::CoolingRestored {
                knobs: vec![knob()],
                emergency: CoolingEmergency::Overheat,
                without_consent: true,
            },
            EventKind::CoolingRestored {
                knobs: vec![knob()],
                emergency: CoolingEmergency::TemperatureUnreadable,
                without_consent: false,
            },
        ] {
            assert_eq!(
                brief(event.clone()),
                serde_json::to_value(&event).unwrap(),
                "{event:?}"
            );
        }
    }

    /// The codes are written by hand, so compare them with the wire names.
    #[test]
    fn rejected_change_codes_match_the_wire_names() {
        for error in [
            ApiError::UnknownKnob { knob: knob() },
            ApiError::DuplicateKnob { knob: knob() },
            ApiError::KnobRejected {
                knob: knob(),
                rejection: aituner_schema::Rejection::DeltaTooLarge { max: 5 },
            },
            ApiError::NoGoal,
            ApiError::Stopped,
            ApiError::MonitorOnly,
            ApiError::GuardTripped,
            ApiError::GuardNotTripped,
            ApiError::EmptyChange,
            ApiError::NoCandidate,
            ApiError::ReadbackMismatch {
                knob: knob(),
                wrote: 1,
                read: 0,
            },
            ApiError::hardware("m"),
            ApiError::Malformed {
                message: "m".into(),
            },
            ApiError::VersionMismatch { expected: 1 },
            ApiError::LineTooLong { max_bytes: 1 },
            ApiError::Platform {
                message: "m".into(),
            },
            ApiError::Sleeping,
            ApiError::ConsentRequired,
        ] {
            let wire = serde_json::to_value(&error).unwrap();
            let event = EventKind::ChangeRejected { error };
            assert_eq!(brief(event)["code"], wire["code"]);
        }
    }

    #[test]
    fn kernel_error_brief_round_trips() {
        let brief = KernelErrorBrief {
            kind: KernelErrorKind::NvidiaXid { xid: Some(79) },
            cpu: None,
        };
        let value = serde_json::to_value(&brief).unwrap();
        assert_eq!(value, json!({"kind": "nvidia_xid", "xid": 79, "cpu": null}));
        assert_eq!(
            serde_json::from_value::<KernelErrorBrief>(value).unwrap(),
            brief
        );
    }

    /// A window as stored by every version so far: no `busy_minutes`.
    fn stored(load: bool) -> WindowSummary {
        serde_json::from_value(json!({
            "phase_id": "co",
            "pattern": if load { "cpu_single_core_light" } else { "idle" },
            "cpu": if load { json!(2) } else { json!(null) },
            "minutes": 12,
            "load": load,
            "metrics": [],
            "iterations_per_s": if load { 3.5 } else { 0.0 },
            "mismatches": 0,
            "kernel_errors": [{"kind": "mce", "cpu": 4}],
        }))
        .unwrap()
    }

    #[test]
    fn a_window_without_load_is_told_as_an_observation_of_normal_use() {
        let window = WindowSummary {
            busy_minutes: Some(7),
            ..stored(false)
        };
        assert_eq!(
            serde_json::to_value(WindowBrief::from(&window)).unwrap(),
            json!({
                "phase_id": "co",
                "observation": "normal_use",
                "minutes": 12,
                "busy_minutes": 7,
                "metrics": [],
                "kernel_errors": [{"kind": "mce", "cpu": 4}],
            })
        );
        // Where use cannot be told the busy minutes are not there at all,
        // which is not the same as none.
        let unknown = serde_json::to_value(WindowBrief::from(&stored(false))).unwrap();
        assert!(unknown.get("busy_minutes").is_none(), "{unknown}");
        for name in ["pattern", "iterations_per_s", "load", "cpu", "mismatches"] {
            assert!(unknown.get(name).is_none(), "{name}: {unknown}");
        }
    }

    #[test]
    fn a_window_with_load_keeps_its_shape() {
        assert_eq!(
            serde_json::to_value(WindowBrief::from(&stored(true))).unwrap(),
            json!({
                "phase_id": "co",
                "pattern": "cpu_single_core_light",
                "cpu": 2,
                "minutes": 12,
                "load": true,
                "metrics": [],
                "iterations_per_s": 3.5,
                "mismatches": 0,
                "kernel_errors": [{"kind": "mce", "cpu": 4}],
            })
        );
    }

    #[test]
    fn a_window_says_that_its_load_crashed_and_only_then() {
        let window = WindowSummary {
            load_crashed: true,
            ..stored(true)
        };
        let sent = serde_json::to_value(WindowBrief::from(&window)).unwrap();
        assert_eq!(sent["load_crashed"], true);
        assert_eq!(
            serde_json::from_value::<WindowBrief>(sent).unwrap(),
            WindowBrief::Load(window)
        );
        assert!(!stored(true).load_crashed);
    }

    #[test]
    fn both_shapes_are_read_back_as_what_they_are() {
        for (window, observation) in [(stored(true), false), (stored(false), true)] {
            let brief = WindowBrief::from(&window);
            assert_eq!(matches!(brief, WindowBrief::Observation(_)), observation);
            let again: WindowBrief =
                serde_json::from_value(serde_json::to_value(&brief).unwrap()).unwrap();
            assert_eq!(again, brief);
        }
    }

    #[test]
    fn windows_stored_before_the_busy_minutes_are_sent_in_the_new_form() {
        // The text of an old row, as it is in the history.
        let old = r#"{"phase_id":"co","pattern":"idle","cpu":null,"minutes":30,"load":false,
            "metrics":[],"iterations_per_s":0.0,"mismatches":0,"kernel_errors":[]}"#;
        let window: WindowSummary = serde_json::from_str(old).unwrap();
        assert_eq!(window.busy_minutes, None);
        let sent = serde_json::to_value(WindowBrief::from(&window)).unwrap();
        assert_eq!(sent["observation"], "normal_use");
        assert_eq!(sent["minutes"], 30);
        assert!(sent.get("load").is_none() && sent.get("pattern").is_none());
    }

    #[test]
    fn core_busy_minutes_are_sent_as_figures_only() {
        let window = WindowSummary {
            core_busy_minutes: vec![CoreBusy {
                core: 2,
                minutes: 7,
            }],
            ..stored(false)
        };
        let sent = serde_json::to_value(WindowBrief::from(&window)).unwrap();
        assert_eq!(
            sent["core_busy_minutes"],
            json!([{"core": 2, "minutes": 7}])
        );
        assert!(sent.get("load").is_none() && sent.get("pattern").is_none());
        let empty = serde_json::to_value(WindowBrief::from(&stored(false))).unwrap();
        assert!(empty.get("core_busy_minutes").is_none(), "{empty}");
    }

    #[test]
    fn windows_stored_before_core_busy_minutes_open() {
        let old = r#"{"phase_id":"co","pattern":"idle","cpu":null,"minutes":30,"load":false,
            "metrics":[],"iterations_per_s":0.0,"mismatches":0,"kernel_errors":[]}"#;
        let window: WindowSummary = serde_json::from_str(old).unwrap();
        assert!(window.core_busy_minutes.is_empty());
    }
}
