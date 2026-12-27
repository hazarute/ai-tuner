//! Checks of parsed plans and decisions against the knobs and limit rules.
//!
//! No knob value is clamped: one that breaks a rule is refused with the
//! reason, so the reason can be told to the model.

use std::collections::{BTreeMap, BTreeSet};

use aituner_schema::limits::{check_change, check_margin, moved_away};
use aituner_schema::{
    CoreSelector, Decision, Goal, KnobChange, KnobId, KnobState, MarkDone, PatternKind, Phase,
    Plan, Rejection, TestMode,
};
use serde::{Deserialize, Serialize};

use crate::context::NotRunReason;
use crate::known::Known;

pub(crate) const PHASES: (i64, i64) = (1, 20);
pub(crate) const PATTERNS_PER_PHASE: (i64, i64) = (1, 10);
/// Shortest and longest wait the model may ask for between two consultations.
pub const CONSULT_MINUTES: (u32, u32) = (5, 360);
pub(crate) const SAMPLING_INTERVAL_S: (i64, i64) = (1, 60);
pub(crate) const PATTERN_MINUTES: (i64, i64) = (1, 120);
pub(crate) const PERIOD_MS: (i64, i64) = (100, 60_000);
pub(crate) const MAX_TRIAL_MINUTES: u32 = 480;

/// The boost ceiling knob, as the real module and the simulator name it.
pub const BOOST_KNOBS: &[&str] = &["cpu.boost_limit_mhz", "cpu.boost_override_mhz"];

/// Performance loss in percent that a lowered limit may cost when the model
/// has no say. An estimate until measured on real hardware.
pub const SLOWDOWN_ALLOWANCE_PCT: u32 = 3;

/// The loss accepted under `goal`, given the model's `asked`. Only
/// `cool_quiet` lets the model widen it.
pub fn accepted_slowdown(goal: Goal, asked: Option<u32>) -> u32 {
    match goal {
        Goal::CoolQuiet => asked
            .unwrap_or(SLOWDOWN_ALLOWANCE_PCT)
            .clamp(SLOWDOWN_ALLOWANCE_PCT, 100),
        Goal::CoolPerformance | Goal::HighestPerformance => SLOWDOWN_ALLOWANCE_PCT,
    }
}

/// What decides, besides the limit rules, whether a knob may be moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoostGate {
    /// Only `idle_only` runs a synthetic load on a change.
    pub test_mode: TestMode,
    /// The reached clock stopped rising with the boost limit.
    pub plateau: bool,
    pub real_hardware: bool,
}

/// What decides on a decision besides the rules for single values.
#[derive(Debug, Clone, Copy)]
pub struct Gates<'a> {
    pub boost: BoostGate,
    /// What the CPU limits are known to cost, where that decides.
    pub known: Option<Known<'a>>,
}

impl From<BoostGate> for Gates<'_> {
    fn from(boost: BoostGate) -> Self {
        Self { boost, known: None }
    }
}

/// One reason a plan cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanIssue {
    GoalMismatch,
    ModeMismatch {
        phase: String,
    },
    UnknownKnob {
        phase: String,
        knob: KnobId,
    },
    OutOfRange {
        field: String,
        value: i64,
        min: i64,
        max: i64,
    },
    DuplicatePhaseId {
        id: String,
    },
    MissingPeriod {
        phase: String,
    },
    CoreOutOfRange {
        phase: String,
        core: u32,
        cores: u32,
    },
    EmptyKnobs {
        phase: String,
    },
    BoostWithoutSingleCoreLight {
        phase: String,
    },
    TrialTooLong {
        phase: String,
        minutes: u64,
        max: u32,
    },
    /// An idle-only phase tunes the curve optimizer of a core that none of
    /// its patterns puts a working load on.
    NoLoadOnCore {
        phase: String,
        core: u32,
    },
}

impl PlanIssue {
    /// One English sentence suitable for feeding back to the model.
    pub fn describe(&self) -> String {
        match self {
            Self::GoalMismatch => "The plan's `goal` differs from the user's goal.".to_string(),
            Self::ModeMismatch { phase } => {
                format!("Phase {phase:?} uses a test mode other than the user's.")
            }
            Self::UnknownKnob { phase, knob } => {
                format!("Phase {phase:?} names the unknown knob `{knob}`.")
            }
            Self::OutOfRange {
                field,
                value,
                min,
                max,
            } => format!("`{field}` is {value} but must be between {min} and {max}."),
            Self::DuplicatePhaseId { id } => {
                format!("The phase id {id:?} is used more than once.")
            }
            Self::MissingPeriod { phase } => {
                format!("Phase {phase:?} has a `cpu_transitions` pattern without `period_ms`.")
            }
            Self::CoreOutOfRange { phase, core, cores } => format!(
                "Phase {phase:?} names core {core}, but there are {cores} cores numbered from 0."
            ),
            Self::EmptyKnobs { phase } => format!("Phase {phase:?} lists no knobs."),
            Self::BoostWithoutSingleCoreLight { phase } => format!(
                "Phase {phase:?} lists a boost knob but has no `cpu_single_core_light` pattern."
            ),
            Self::NoLoadOnCore { phase, core } => format!(
                "Phase {phase:?} tunes `cpu.co.core{core}` but no pattern loads core {core}: \
                 use `cpu_single_core_light`, `cpu_single_core_heavy` or `cpu_transitions` with `core` `all`, `each` or {core}, or `cpu_all_core_heavy`. An `idle` pattern does no work."
            ),
            Self::TrialTooLong {
                phase,
                minutes,
                max,
            } => format!(
                "Phase {phase:?} takes {minutes} test minutes after expanding over cores; \
                 the limit is {max}."
            ),
        }
    }
}

/// Outcome of checking a decision: what may be acted on and what was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionReview {
    pub accepted: Vec<KnobChange>,
    pub done: Vec<MarkDone>,
    pub rejected: Vec<Rejected>,
    pub next_consult_minutes: Option<u32>,
}

/// A refused part of a model answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Rejected {
    Action {
        knob: KnobId,
        value: i32,
        reason: RejectReason,
    },
    MarkDone {
        knob: KnobId,
        value: i32,
        reason: RejectReason,
    },
    NextConsult {
        value: u32,
        min: u32,
        max: u32,
    },
    PlanRevision {
        issues: Vec<String>,
    },
    /// A trial was given up with values it did not try: the knobs it would
    /// have changed and that are not tried with the value it had.
    WaitingTrialDropped {
        knobs: Vec<KnobId>,
    },
    /// A trial, which is no limit trial, ended without having been carried
    /// out.
    TrialNotRun {
        values: Vec<KnobChange>,
        why: NotRunReason,
    },
}

/// Why a single knob entry was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum RejectReason {
    UnknownKnob,
    NotInPhase,
    AlreadyDone,
    Duplicate,
    /// Boost above the kept value without a synthetic load to test it.
    BoostNeedsTestLoad,
    /// Boost above the kept value after the reached clock stopped rising.
    BoostPlateau,
    /// Undervolting further on real hardware without a synthetic load.
    #[serde(alias = "real_hardware_normal_co_away_from_stability")]
    CoNeedsTestLoad,
    /// A boost raise on real hardware that is no proven step under
    /// `highest_performance`.
    RealHardwareAutomaticBoostIncrease,
    /// On real hardware: a CPU limit was lowered after the value was decided,
    /// and the value would put it back above what is kept now.
    LoweredSinceDecided,
    /// On real hardware: limit trials were stopped until the user starts
    /// again, because they failed repeatedly, the computer failed at the CPU's
    /// factory voltage settings, or the speed could not be measured.
    LimitTrialsStopped,
    /// On real hardware: the program or the hardware service ended during the
    /// loads of these values, a few times in a row. It is no failure of the
    /// values; they are not tried until the user was seen again.
    LoadEndsProgram,
    /// Raising `gpu.power_limit_w` failed twice without a passed trial of
    /// that knob in between; further raises are stopped until the user starts
    /// again.
    GpuPowerLimitRaiseStopped,
    /// An idle-only test of the curve optimizer of a core that no pattern of
    /// the phase puts a working load on.
    NoLoadOnCore,
    /// While monitoring, a value of a knob that the phase whose tests the
    /// trial runs does not have.
    AnotherPhase,
    /// In idle-only mode, or in normal use when a use source exists, the curve
    /// optimizer of a core that the brain's layout of the processor does not
    /// have, so that no load can be put on it.
    CannotLoadCore,
    /// A limit trial waits to be run and stands in the way. The phases of
    /// the plan may be reordered so that work on other knobs goes on.
    TrialWaits,
    /// On real hardware: the values are what is kept already, so there is
    /// nothing to try.
    AlreadyKept,
    /// On real hardware: the service could not write the value of a limit
    /// trial, or read it back. It is no failure of the value.
    NotWritten,
    /// On real hardware: what a limit trial costs in speed could not be
    /// measured, a few times in a row. It is no failure of the value.
    SpeedNotMeasured,
    /// On real hardware: a CPU limit is to be finished where it is kept, and
    /// nothing was learnt of it under this goal, or what the kept value costs
    /// is not known.
    NeverTried,
    /// On real hardware: a CPU limit is to be finished where it is kept, and
    /// that costs more speed than is accepted.
    TooSlowForGoal {
        slowdown_pct: i32,
        accepted_pct: u32,
    },
    /// On real hardware: the value was measured to cost more speed than is
    /// accepted, or a higher value of the same limit, `at`, was.
    KnownTooSlow {
        at: i32,
        slowdown_pct: i32,
        accepted_pct: u32,
    },
    Limit {
        rejection: Rejection,
    },
}

/// Checks a plan against the user's goal and test mode, the known knobs and
/// the plan range limits. Returns every issue found.
pub fn check_plan(
    plan: &Plan,
    knobs: &[KnobState],
    goal: Goal,
    mode: TestMode,
) -> Result<(), Vec<PlanIssue>> {
    check_plan_with_cores(plan, knobs, None, goal, mode)
}

/// Checks a plan like [`check_plan`], using `layout_cores` (when known) to
/// decide the number of processor cores before falling back to the count of
/// `cpu.co.coreN` knobs.
pub fn check_plan_with_cores(
    plan: &Plan,
    knobs: &[KnobState],
    layout_cores: Option<u32>,
    goal: Goal,
    mode: TestMode,
) -> Result<(), Vec<PlanIssue>> {
    let mut issues = Vec::new();
    if plan.goal != goal {
        issues.push(PlanIssue::GoalMismatch);
    }
    check_range(
        &mut issues,
        || "phases".into(),
        count(plan.phases.len()),
        PHASES,
    );
    let cores = cores_of(layout_cores, core_count(knobs));
    let mut ids = BTreeSet::new();
    for (index, phase) in plan.phases.iter().enumerate() {
        if !ids.insert(phase.id.as_str()) {
            issues.push(PlanIssue::DuplicatePhaseId {
                id: phase.id.clone(),
            });
        }
        check_phase(&mut issues, index, phase, knobs, cores, mode);
        check_boost_phase(&mut issues, phase, goal);
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues)
    }
}

fn check_phase(
    issues: &mut Vec<PlanIssue>,
    index: usize,
    phase: &Phase,
    knobs: &[KnobState],
    cores: u32,
    mode: TestMode,
) {
    let name = || phase.id.clone();
    let path = |field: &str| format!("phases[{index}].{field}");
    if phase.test.mode != mode {
        issues.push(PlanIssue::ModeMismatch { phase: name() });
    }
    if phase.knobs.is_empty() {
        issues.push(PlanIssue::EmptyKnobs { phase: name() });
    }
    for knob in &phase.knobs {
        if find(knobs, knob).is_none() {
            issues.push(PlanIssue::UnknownKnob {
                phase: name(),
                knob: knob.clone(),
            });
        }
    }
    check_range(
        issues,
        || path("consult.after_minutes"),
        phase.consult.after_minutes.into(),
        (CONSULT_MINUTES.0.into(), CONSULT_MINUTES.1.into()),
    );
    check_range(
        issues,
        || path("sampling.interval_s"),
        phase.sampling.interval_s.into(),
        SAMPLING_INTERVAL_S,
    );
    check_range(
        issues,
        || path("test.patterns"),
        count(phase.test.patterns.len()),
        PATTERNS_PER_PHASE,
    );
    let mut trial_minutes: u64 = 0;
    for (i, pattern) in phase.test.patterns.iter().enumerate() {
        let path = |field: &str| path(&format!("test.patterns[{i}].{field}"));
        check_range(
            issues,
            || path("minutes"),
            pattern.minutes.into(),
            PATTERN_MINUTES,
        );
        if pattern.kind == PatternKind::CpuTransitions {
            match pattern.period_ms {
                None => issues.push(PlanIssue::MissingPeriod { phase: name() }),
                Some(period) => check_range(
                    issues,
                    || path("period_ms"),
                    i64::try_from(period).unwrap_or(i64::MAX),
                    PERIOD_MS,
                ),
            }
        }
        // How many times the pattern runs: once per core it is spread over.
        let runs = match (is_single_core(pattern.kind), pattern.core) {
            (false, _) => 1,
            (true, CoreSelector::All | CoreSelector::Each) => cores,
            (true, CoreSelector::One(core)) => {
                if core >= cores {
                    issues.push(PlanIssue::CoreOutOfRange {
                        phase: name(),
                        core,
                        cores,
                    });
                }
                1
            }
        };
        trial_minutes =
            trial_minutes.saturating_add(u64::from(pattern.minutes).saturating_mul(runs.into()));
    }
    // Idle-only tests are loads of ours: a core whose curve optimizer is
    // tuned has to get a working one, or what passes was never tried.
    if mode == TestMode::IdleOnly {
        for knob in &phase.knobs {
            let Some(core) = knob
                .as_str()
                .strip_prefix("cpu.co.core")
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let loaded = phase.test.patterns.iter().any(|p| match p.kind {
                PatternKind::Idle => false,
                PatternKind::CpuAllCoreHeavy => true,
                _ => {
                    matches!(p.core, CoreSelector::All | CoreSelector::Each)
                        || p.core == CoreSelector::One(core)
                }
            });
            if !loaded {
                issues.push(PlanIssue::NoLoadOnCore {
                    phase: name(),
                    core,
                });
            }
        }
    }
    if trial_minutes > u64::from(MAX_TRIAL_MINUTES) {
        issues.push(PlanIssue::TrialTooLong {
            phase: name(),
            minutes: trial_minutes,
            max: MAX_TRIAL_MINUTES,
        });
    }
}

/// Under `highest_performance` a phase with a boost knob has to drive one core
/// to its highest clock.
fn check_boost_phase(issues: &mut Vec<PlanIssue>, phase: &Phase, goal: Goal) {
    let boosts = goal == Goal::HighestPerformance && phase.knobs.iter().any(is_boost_knob);
    let tested = phase
        .test
        .patterns
        .iter()
        .any(|p| p.kind == PatternKind::CpuSingleCoreLight);
    if boosts && !tested {
        issues.push(PlanIssue::BoostWithoutSingleCoreLight {
            phase: phase.id.clone(),
        });
    }
}

/// Whether `id` is one of [`BOOST_KNOBS`].
pub fn is_boost_knob(id: &KnobId) -> bool {
    BOOST_KNOBS.contains(&id.as_str())
}

/// Whether taking a boost knob that holds `from` to `value` raises boost: only
/// what ends above factory does, so coming back to factory does not.
pub fn raises_boost(factory: i32, from: i32, value: i32) -> bool {
    value > from.max(factory)
}

impl BoostGate {
    /// Whether the knob in `state` may be moved to `value`.
    fn check(self, state: &KnobState, value: i32) -> Result<(), RejectReason> {
        let untested = self.test_mode == TestMode::NormalUse;
        if is_boost_knob(&state.spec.id) && raises_boost(state.factory, state.lkg, value) {
            if untested {
                return Err(RejectReason::BoostNeedsTestLoad);
            }
            if self.plateau {
                return Err(RejectReason::BoostPlateau);
            }
        }
        if self.real_hardware
            && untested
            && state.spec.id.as_str().starts_with("cpu.co.core")
            && moved_away(&state.spec, state.current, value)
        {
            return Err(RejectReason::CoNeedsTestLoad);
        }
        Ok(())
    }
}

fn check_range(
    issues: &mut Vec<PlanIssue>,
    field: impl FnOnce() -> String,
    value: i64,
    (min, max): (i64, i64),
) {
    if value < min || value > max {
        issues.push(PlanIssue::OutOfRange {
            field: field(),
            value,
            min,
            max,
        });
    }
}

fn count(len: usize) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX)
}

fn is_single_core(kind: PatternKind) -> bool {
    match kind {
        PatternKind::CpuSingleCoreLight
        | PatternKind::CpuSingleCoreHeavy
        | PatternKind::CpuTransitions => true,
        PatternKind::CpuAllCoreHeavy | PatternKind::Idle => false,
    }
}

/// Number of CPU cores: the processor layout count when known, else the
/// count of `cpu.co.coreN` knobs.
pub fn cores_of(layout_cores: Option<u32>, knob_cores: u32) -> u32 {
    layout_cores.filter(|&n| n > 0).unwrap_or(knob_cores)
}

/// Number of CPU cores, taken from the `cpu.co.coreN` knobs.
pub fn core_count(knobs: &[KnobState]) -> u32 {
    let cores = knobs
        .iter()
        .filter(|k| {
            k.spec
                .id
                .as_str()
                .strip_prefix("cpu.co.core")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .count();
    u32::try_from(cores).unwrap_or(u32::MAX)
}

fn find<'a>(knobs: &'a [KnobState], id: &KnobId) -> Option<&'a KnobState> {
    knobs.iter().find(|k| &k.spec.id == id)
}

/// Checks the knob values and consult delay of a decision.
///
/// `phase_knobs` are the knobs that may be touched now, `done` those already
/// finished and `failures` the values at which each knob was seen to fail.
/// `plan_revision` is not looked at; check it with [`check_plan`].
/// `gates` holds what else limits raising boost and undervolting, and what is
/// known of the CPU limits.
pub fn check_decision(
    d: &Decision,
    knobs: &[KnobState],
    goal: Goal,
    phase_knobs: &[KnobId],
    done: &[KnobId],
    failures: &BTreeMap<KnobId, Vec<i32>>,
    gates: Gates<'_>,
) -> DecisionReview {
    let mut review = DecisionReview {
        accepted: Vec::new(),
        done: Vec::new(),
        rejected: Vec::new(),
        next_consult_minutes: None,
    };
    let mut seen = BTreeSet::new();
    // The first failing rule wins. `unchanged_ok` lets a knob be finished at
    // its last known good value without passing the rules for a change.
    let mut judge = |knob: &KnobId, value: i32, unchanged_ok: bool| {
        let first = seen.insert(knob.clone());
        let state = find(knobs, knob).ok_or(RejectReason::UnknownKnob)?;
        if !phase_knobs.contains(knob) {
            return Err(RejectReason::NotInPhase);
        }
        if !first {
            return Err(RejectReason::Duplicate);
        }
        let limit = |rejection| RejectReason::Limit { rejection };
        if !(unchanged_ok && value == state.lkg) {
            check_change(
                &state.spec,
                state.factory,
                state.current,
                state.lkg,
                Some(goal),
                value,
            )
            .map_err(limit)?;
        }
        let failed_at = failures.get(knob).map_or(&[][..], Vec::as_slice);
        check_margin(&state.spec, state.factory, value, failed_at).map_err(limit)?;
        if done.contains(knob) {
            return Err(RejectReason::AlreadyDone);
        }
        // Finishing a knob at its kept value changes nothing.
        if !(unchanged_ok && value == state.lkg) {
            gates.boost.check(state, value)?;
        }
        Ok(())
    };
    for change in &d.actions {
        match judge(&change.knob, change.value, false) {
            Ok(()) => review.accepted.push(change.clone()),
            Err(reason) => review.rejected.push(Rejected::Action {
                knob: change.knob.clone(),
                value: change.value,
                reason,
            }),
        }
    }
    let lkg_of = |knob: &KnobId| find(knobs, knob).map(|k| k.lkg);
    for mark in &d.mark_done {
        let judged = judge(&mark.knob, mark.final_value, true).and_then(|()| {
            let stays = lkg_of(&mark.knob) == Some(mark.final_value);
            let known = gates.known.filter(|_| stays);
            match known.and_then(|known| known.finish_refusal(knobs, &mark.knob)) {
                Some(reason) => Err(reason),
                None => Ok(()),
            }
        });
        match judged {
            Ok(()) => review.done.push(mark.clone()),
            Err(reason) => review.rejected.push(Rejected::MarkDone {
                knob: mark.knob.clone(),
                value: mark.final_value,
                reason,
            }),
        }
    }
    if let Some(known) = &gates.known {
        refuse_known_slow(&mut review, known, knobs);
    }
    if let Some(value) = d.next_consult_minutes {
        let (min, max) = CONSULT_MINUTES;
        if (min..=max).contains(&value) {
            review.next_consult_minutes = Some(value);
        } else {
            review
                .rejected
                .push(Rejected::NextConsult { value, min, max });
        }
    }
    review
}

/// Refuses what is known to cost too much speed among the values of `review`
/// that are to be tried. Those that are left run without it, so they are judged
/// again.
fn refuse_known_slow(review: &mut DecisionReview, known: &Known<'_>, knobs: &[KnobState]) {
    let change = |mark: &MarkDone| KnobChange {
        knob: mark.knob.clone(),
        value: mark.final_value,
    };
    let stays = |c: &KnobChange| find(knobs, &c.knob).is_some_and(|k| k.lkg == c.value);
    loop {
        let finals = review.done.iter().map(change).filter(|c| !stays(c));
        let tried: Vec<KnobChange> = review.accepted.iter().cloned().chain(finals).collect();
        let refused: Vec<(KnobChange, RejectReason)> = tried
            .iter()
            .filter_map(|c| Some((c.clone(), known.slow_refusal(knobs, &tried, c)?)))
            .collect();
        if refused.is_empty() {
            return;
        }
        for (KnobChange { knob, value }, reason) in refused {
            let acted = review.accepted.iter().any(|c| c.knob == knob);
            review.accepted.retain(|c| c.knob != knob);
            review.done.retain(|m| m.knob != knob);
            review.rejected.push(match acted {
                true => Rejected::Action {
                    knob,
                    value,
                    reason,
                },
                false => Rejected::MarkDone {
                    knob,
                    value,
                    reason,
                },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aituner_schema::{
        ConsultRule, DECISION_SCHEMA, Direction, KnobSpec, PLAN_SCHEMA, PhaseTest, PlannedPattern,
        Sampling, Unit,
    };

    const BOOST: &str = "cpu.boost_override_mhz";

    fn id(s: &str) -> KnobId {
        KnobId::try_from(s).unwrap()
    }

    fn core(n: u32) -> KnobId {
        id(&format!("cpu.co.core{n}"))
    }

    fn co_state(n: u32) -> KnobState {
        KnobState {
            spec: KnobSpec {
                id: core(n),
                unit: Unit::Step,
                step: 1,
                hw_min: -50,
                hw_max: 30,
                safe_min: -40,
                safe_max: 10,
                max_delta_per_change: 5,
                stable_direction: Direction::Increase,
                min_margin_steps: 3,
                above_factory_requires_highest_performance: false,
                never_above_factory: false,
                factory_on_overheat: false,
                label: None,
                readback: true,
            },
            factory: 0,
            lkg: 0,
            current: 0,
            effective_min: -40,
            effective_max: 10,
        }
    }

    /// Eight Curve Optimizer cores followed by the boost override knob.
    fn knobs() -> Vec<KnobState> {
        let mut v: Vec<_> = (0..8).map(co_state).collect();
        let mut boost = co_state(0);
        boost.spec = KnobSpec {
            id: id(BOOST),
            unit: Unit::Mhz,
            step: 25,
            hw_min: 0,
            hw_max: 200,
            safe_min: 0,
            safe_max: 200,
            max_delta_per_change: 50,
            stable_direction: Direction::Decrease,
            min_margin_steps: 1,
            above_factory_requires_highest_performance: true,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
            readback: true,
        };
        boost.effective_min = 0;
        boost.effective_max = 0;
        v.push(boost);
        v
    }

    /// `knobs()` with core 3 moved to `value`.
    fn knobs_with_core3(value: i32) -> Vec<KnobState> {
        let mut v = knobs();
        v[3].current = value;
        v[3].lkg = value;
        v
    }

    fn pattern(kind: PatternKind, core: CoreSelector, minutes: u32) -> PlannedPattern {
        PlannedPattern {
            kind,
            core,
            minutes,
            period_ms: None,
        }
    }

    fn phase(id: &str) -> Phase {
        Phase {
            id: id.into(),
            knobs: vec![core(0), core(1)],
            strategy: String::new(),
            test: PhaseTest {
                mode: TestMode::IdleOnly,
                patterns: vec![pattern(PatternKind::CpuAllCoreHeavy, CoreSelector::All, 5)],
            },
            sampling: Sampling::default(),
            watch_logs: Vec::new(),
            success: String::new(),
            consult: ConsultRule::default(),
        }
    }

    fn plan() -> Plan {
        Plan {
            schema: PLAN_SCHEMA.into(),
            goal: Goal::CoolPerformance,
            rationale: String::new(),
            phases: vec![phase("p1")],
        }
    }

    /// [`plan`] over a knob that is not a curve optimizer, so that what a
    /// test is about is not mixed with the load that those need.
    fn plan_over_boost() -> Plan {
        let mut p = plan();
        p.phases[0].knobs = vec![id(BOOST)];
        p
    }

    fn check(p: &Plan) -> Result<(), Vec<PlanIssue>> {
        check_plan(p, &knobs(), Goal::CoolPerformance, TestMode::IdleOnly)
    }

    #[test]
    fn a_plan_answered_with_the_former_name_of_a_goal_is_of_that_goal() {
        let old = Plan {
            goal: Goal::HighestPerformance,
            ..plan_over_boost()
        };
        let text = serde_json::to_string(&old)
            .unwrap()
            .replace("\"highest_performance\"", "\"push_limits\"");
        assert!(text.contains("\"push_limits\""), "{text}");

        let plan = crate::parse::parse_plan(&text).expect("the answer is read");

        assert_eq!(plan.goal, Goal::HighestPerformance);
        let issues = check_plan(
            &plan,
            &knobs(),
            Goal::HighestPerformance,
            TestMode::IdleOnly,
        );
        assert!(
            !format!("{issues:?}").contains("GoalMismatch"),
            "{issues:?}"
        );
    }

    fn out_of_range(field: &str, value: i64, min: i64, max: i64) -> PlanIssue {
        PlanIssue::OutOfRange {
            field: field.into(),
            value,
            min,
            max,
        }
    }

    fn decision(actions: &[(KnobId, i32)], mark_done: &[(KnobId, i32)]) -> Decision {
        Decision {
            schema: DECISION_SCHEMA.into(),
            actions: actions
                .iter()
                .map(|(knob, value)| KnobChange {
                    knob: knob.clone(),
                    value: *value,
                })
                .collect(),
            mark_done: mark_done
                .iter()
                .map(|(knob, value)| MarkDone {
                    knob: knob.clone(),
                    final_value: *value,
                })
                .collect(),
            plan_revision: None,
            explain: "x".into(),
            next_consult_minutes: None,
            max_slowdown_pct: None,
        }
    }

    /// Reviews `d` with every knob allowed and nothing done or failed.
    fn review(d: &Decision, knobs: &[KnobState]) -> DecisionReview {
        review_with(d, knobs, &[], &BTreeMap::new())
    }

    fn review_with(
        d: &Decision,
        knobs: &[KnobState],
        done: &[KnobId],
        failures: &BTreeMap<KnobId, Vec<i32>>,
    ) -> DecisionReview {
        let allowed: Vec<KnobId> = knobs.iter().map(|k| k.spec.id.clone()).collect();
        check_decision(
            d,
            knobs,
            Goal::CoolPerformance,
            &allowed,
            done,
            failures,
            ungated().into(),
        )
    }

    /// Nothing but the limit rules.
    fn ungated() -> BoostGate {
        BoostGate {
            test_mode: TestMode::IdleOnly,
            plateau: false,
            real_hardware: false,
        }
    }

    fn action(knob: KnobId, value: i32, reason: RejectReason) -> Rejected {
        Rejected::Action {
            knob,
            value,
            reason,
        }
    }

    fn marked(knob: KnobId, value: i32, reason: RejectReason) -> Rejected {
        Rejected::MarkDone {
            knob,
            value,
            reason,
        }
    }

    fn limit(rejection: Rejection) -> RejectReason {
        RejectReason::Limit { rejection }
    }

    fn margin_at_minus_20() -> RejectReason {
        limit(Rejection::MarginTooSmall {
            failed_at: -20,
            min_margin_steps: 3,
        })
    }

    fn core3_failed_at_minus_20() -> BTreeMap<KnobId, Vec<i32>> {
        BTreeMap::from([(core(3), vec![-20])])
    }

    #[test]
    fn an_idle_only_phase_must_load_every_core_it_tunes() {
        let planned = |patterns: Vec<PlannedPattern>| {
            let mut p = plan();
            p.phases[0].test.patterns = patterns;
            p
        };
        let missing = |core| PlanIssue::NoLoadOnCore {
            phase: "p1".into(),
            core,
        };
        // Idling loads nothing: both tuned cores are named.
        let idle = planned(vec![pattern(PatternKind::Idle, CoreSelector::All, 5)]);
        assert_eq!(check(&idle), Err(vec![missing(0), missing(1)]));
        // A single-core load on one of them leaves the other.
        let one = planned(vec![pattern(
            PatternKind::CpuSingleCoreLight,
            CoreSelector::One(0),
            5,
        )]);
        assert_eq!(check(&one), Err(vec![missing(1)]));
        // On another core is no help at all.
        let other = planned(vec![pattern(
            PatternKind::CpuSingleCoreLight,
            CoreSelector::One(5),
            5,
        )]);
        assert_eq!(check(&other), Err(vec![missing(0), missing(1)]));
        // Every way to load them.
        for patterns in [
            vec![
                pattern(PatternKind::CpuSingleCoreLight, CoreSelector::One(0), 5),
                pattern(PatternKind::CpuSingleCoreHeavy, CoreSelector::One(1), 5),
            ],
            vec![pattern(
                PatternKind::CpuSingleCoreLight,
                CoreSelector::All,
                1,
            )],
            vec![pattern(
                PatternKind::CpuSingleCoreHeavy,
                CoreSelector::Each,
                1,
            )],
            vec![pattern(PatternKind::CpuAllCoreHeavy, CoreSelector::All, 5)],
        ] {
            assert_eq!(check(&planned(patterns.clone())), Ok(()), "{patterns:?}");
        }
        // In normal use nothing of ours is run: the watching needs no load.
        let mut normal = idle.clone();
        normal.phases[0].test.mode = TestMode::NormalUse;
        assert_eq!(
            check_plan(
                &normal,
                &knobs(),
                Goal::CoolPerformance,
                TestMode::NormalUse
            ),
            Ok(())
        );
        // And a phase with no curve-optimizer knob is not asked for a load.
        let mut boost_only = idle;
        boost_only.phases[0].knobs = vec![id(BOOST)];
        assert_eq!(check(&boost_only), Ok(()));
        assert!(missing(3).describe().contains("`cpu.co.core3`"));
    }

    #[test]
    fn valid_plan_passes() {
        assert_eq!(check(&plan()), Ok(()));
    }

    #[test]
    fn consult_after_minutes_bounds() {
        let field = "phases[0].consult.after_minutes";
        for bad in [4, 361] {
            let mut p = plan();
            p.phases[0].consult.after_minutes = bad;
            assert_eq!(
                check(&p),
                Err(vec![out_of_range(field, bad.into(), 5, 360)])
            );
        }
        for good in [5, 360] {
            let mut p = plan();
            p.phases[0].consult.after_minutes = good;
            assert_eq!(check(&p), Ok(()));
        }
    }

    #[test]
    fn pattern_minutes_bounds() {
        let field = "phases[0].test.patterns[0].minutes";
        for bad in [0, 121] {
            let mut p = plan();
            p.phases[0].test.patterns[0].minutes = bad;
            assert_eq!(
                check(&p),
                Err(vec![out_of_range(field, bad.into(), 1, 120)])
            );
        }
        for good in [1, 120] {
            let mut p = plan();
            p.phases[0].test.patterns[0].minutes = good;
            assert_eq!(check(&p), Ok(()));
        }
    }

    #[test]
    fn sampling_phase_pattern_and_period_bounds() {
        for (interval, ok) in [(0, false), (1, true), (60, true), (61, false)] {
            let mut p = plan_over_boost();
            p.phases[0].sampling.interval_s = interval;
            assert_eq!(check(&p).is_ok(), ok, "interval {interval}");
        }
        for (count, ok) in [(0, false), (1, true), (20, true), (21, false)] {
            let mut p = plan_over_boost();
            p.phases = (0..count).map(|i| phase(&format!("p{i}"))).collect();
            assert_eq!(check(&p).is_ok(), ok, "phases {count}");
        }
        for (count, ok) in [(0, false), (1, true), (10, true), (11, false)] {
            let mut p = plan_over_boost();
            p.phases[0].test.patterns =
                vec![pattern(PatternKind::Idle, CoreSelector::All, 1); count];
            assert_eq!(check(&p).is_ok(), ok, "patterns {count}");
        }
        for (period, ok) in [(99, false), (100, true), (60_000, true), (60_001, false)] {
            let mut p = plan_over_boost();
            p.phases[0].test.patterns[0] =
                pattern(PatternKind::CpuTransitions, CoreSelector::One(0), 5);
            p.phases[0].test.patterns[0].period_ms = Some(period);
            assert_eq!(check(&p).is_ok(), ok, "period {period}");
        }
    }

    #[test]
    fn mode_mismatch_rejected() {
        let mut p = plan();
        p.phases[0].test.mode = TestMode::NormalUse;
        assert_eq!(
            check(&p),
            Err(vec![PlanIssue::ModeMismatch { phase: "p1".into() }])
        );
    }

    #[test]
    fn unknown_knob_in_plan() {
        let mut p = plan();
        p.phases[0].knobs.push(core(8));
        assert_eq!(
            check(&p),
            Err(vec![PlanIssue::UnknownKnob {
                phase: "p1".into(),
                knob: core(8),
            }])
        );
    }

    #[test]
    fn transitions_without_period() {
        let mut p = plan();
        p.phases[0].test.patterns[0] = pattern(PatternKind::CpuTransitions, CoreSelector::All, 5);
        assert_eq!(
            check(&p),
            Err(vec![PlanIssue::MissingPeriod { phase: "p1".into() }])
        );
    }

    #[test]
    fn trial_too_long_rejected() {
        let mut p = plan();
        p.phases[0].test.patterns = vec![pattern(
            PatternKind::CpuSingleCoreLight,
            CoreSelector::Each,
            61,
        )];
        assert_eq!(
            check(&p),
            Err(vec![PlanIssue::TrialTooLong {
                phase: "p1".into(),
                minutes: 488,
                max: 480,
            }])
        );
        p.phases[0].test.patterns[0].minutes = 60;
        assert_eq!(check(&p), Ok(()));
    }

    #[test]
    fn only_single_core_kinds_expand_over_cores() {
        for kind in [
            PatternKind::CpuSingleCoreLight,
            PatternKind::CpuSingleCoreHeavy,
            PatternKind::CpuTransitions,
        ] {
            for (selector, ok) in [
                (CoreSelector::All, false),
                (CoreSelector::Each, false),
                (CoreSelector::One(7), true),
            ] {
                let mut p = plan_over_boost();
                p.phases[0].test.patterns = vec![pattern(kind, selector, 61)];
                p.phases[0].test.patterns[0].period_ms = Some(1000);
                assert_eq!(check(&p).is_ok(), ok, "{kind:?} {selector:?}");
            }
        }
        for kind in [PatternKind::CpuAllCoreHeavy, PatternKind::Idle] {
            for selector in [CoreSelector::All, CoreSelector::Each, CoreSelector::One(99)] {
                let mut p = plan_over_boost();
                p.phases[0].test.patterns = vec![pattern(kind, selector, 120)];
                assert_eq!(check(&p), Ok(()), "{kind:?} {selector:?}");
            }
        }
    }

    #[test]
    fn core_out_of_range_counts_only_core_knobs() {
        let mut p = plan_over_boost();
        p.phases[0].test.patterns = vec![pattern(
            PatternKind::CpuSingleCoreHeavy,
            CoreSelector::One(8),
            5,
        )];
        assert_eq!(
            check(&p),
            Err(vec![PlanIssue::CoreOutOfRange {
                phase: "p1".into(),
                core: 8,
                cores: 8,
            }])
        );
    }

    #[test]
    fn empty_phase_knobs_rejected() {
        let mut p = plan();
        p.phases[0].knobs.clear();
        assert_eq!(
            check(&p),
            Err(vec![PlanIssue::EmptyKnobs { phase: "p1".into() }])
        );
    }

    #[test]
    fn every_issue_is_returned() {
        let mut p = plan();
        p.goal = Goal::HighestPerformance;
        p.phases.push(phase("p1"));
        p.phases[1].knobs.clear();
        p.phases[1].consult.after_minutes = 0;
        assert_eq!(
            check(&p),
            Err(vec![
                PlanIssue::GoalMismatch,
                PlanIssue::DuplicatePhaseId { id: "p1".into() },
                PlanIssue::EmptyKnobs { phase: "p1".into() },
                out_of_range("phases[1].consult.after_minutes", 0, 5, 360),
            ])
        );
    }

    #[test]
    fn huge_numbers_do_not_overflow() {
        let mut p = plan();
        p.phases[0].consult.after_minutes = u32::MAX;
        p.phases[0].sampling.interval_s = u32::MAX;
        p.phases[0].test.patterns =
            vec![pattern(PatternKind::CpuTransitions, CoreSelector::Each, u32::MAX); 2];
        p.phases[0].test.patterns[0].period_ms = Some(u64::MAX);
        p.phases[0].test.patterns[1].core = CoreSelector::One(u32::MAX);
        p.phases[0].test.patterns[1].period_ms = Some(1000);
        let issues = check(&p).unwrap_err();
        assert!(issues.contains(&out_of_range(
            "phases[0].test.patterns[0].period_ms",
            i64::MAX,
            100,
            60_000
        )));
        assert!(issues.contains(&PlanIssue::TrialTooLong {
            phase: "p1".into(),
            minutes: u64::from(u32::MAX) * 9,
            max: 480,
        }));

        let d = decision(&[(core(0), i32::MIN)], &[(core(1), i32::MAX)]);
        let failures = BTreeMap::from([(core(1), vec![i32::MAX])]);
        let r = review_with(&d, &knobs(), &[], &failures);
        assert_eq!(r.rejected.len(), 2);
    }

    #[test]
    fn plan_issues_describe_themselves() {
        assert_eq!(
            out_of_range("phases", 0, 1, 20).describe(),
            "`phases` is 0 but must be between 1 and 20."
        );
        assert_eq!(
            PlanIssue::TrialTooLong {
                phase: "p1".into(),
                minutes: 488,
                max: 480,
            }
            .describe(),
            "Phase \"p1\" takes 488 test minutes after expanding over cores; the limit is 480."
        );
    }

    #[test]
    fn valid_decision_is_accepted() {
        let mut d = decision(&[(core(0), -5)], &[(core(1), 0)]);
        d.next_consult_minutes = Some(45);
        let r = review(&d, &knobs());
        assert_eq!(r.accepted, d.actions);
        assert_eq!(r.done, d.mark_done);
        assert!(r.rejected.is_empty());
        assert_eq!(r.next_consult_minutes, Some(45));
    }

    #[test]
    fn only_cool_quiet_lets_the_model_widen_the_accepted_slowdown() {
        assert_eq!(SLOWDOWN_ALLOWANCE_PCT, 3);
        for (asked, quiet) in [
            (None, 3),
            (Some(0), 3),
            (Some(2), 3),
            (Some(3), 3),
            (Some(4), 4),
            (Some(20), 20),
            (Some(100), 100),
            (Some(101), 100),
            (Some(u32::MAX), 100),
        ] {
            assert_eq!(
                accepted_slowdown(Goal::CoolQuiet, asked),
                quiet,
                "{asked:?}"
            );
            for goal in [Goal::CoolPerformance, Goal::HighestPerformance] {
                assert_eq!(accepted_slowdown(goal, asked), 3, "{goal:?} {asked:?}");
            }
        }
    }

    #[test]
    fn out_of_range_action_rejected_not_clamped() {
        let r = review(&decision(&[(core(0), -41)], &[]), &knobs());
        assert!(r.accepted.is_empty());
        assert_eq!(
            r.rejected,
            vec![action(
                core(0),
                -41,
                limit(Rejection::OutOfSafeRange { min: -40, max: 10 })
            )]
        );
    }

    #[test]
    fn unknown_knob_in_decision() {
        let d = decision(&[(core(8), -1)], &[(core(9), 0)]);
        let r = review(&d, &knobs());
        assert_eq!(
            r.rejected,
            vec![
                action(core(8), -1, RejectReason::UnknownKnob),
                marked(core(9), 0, RejectReason::UnknownKnob),
            ]
        );
    }

    #[test]
    fn duplicate_across_lists_rejected() {
        let r = review(&decision(&[(core(3), -3)], &[(core(3), 0)]), &knobs());
        assert_eq!(r.accepted.len(), 1);
        assert!(r.done.is_empty());
        assert_eq!(
            r.rejected,
            vec![marked(core(3), 0, RejectReason::Duplicate)]
        );
    }

    #[test]
    fn duplicate_even_when_first_was_rejected() {
        let r = review(&decision(&[(core(3), -41), (core(3), -3)], &[]), &knobs());
        assert!(r.accepted.is_empty());
        assert_eq!(r.rejected[1], action(core(3), -3, RejectReason::Duplicate));
    }

    #[test]
    fn goal_forbids_above_factory() {
        let d = decision(&[(id(BOOST), 50)], &[]);
        let r = check_decision(
            &d,
            &knobs(),
            Goal::CoolQuiet,
            &[id(BOOST)],
            &[],
            &BTreeMap::new(),
            ungated().into(),
        );
        assert_eq!(
            r.rejected,
            vec![action(
                id(BOOST),
                50,
                limit(Rejection::GoalForbidsAboveFactory { factory: 0 })
            )]
        );
        let r = check_decision(
            &d,
            &knobs(),
            Goal::HighestPerformance,
            &[id(BOOST)],
            &[],
            &BTreeMap::new(),
            ungated().into(),
        );
        assert_eq!(r.accepted, d.actions);
    }

    #[test]
    fn delta_too_large_rejected() {
        let r = review(&decision(&[(core(0), -6)], &[]), &knobs());
        assert_eq!(
            r.rejected,
            vec![action(
                core(0),
                -6,
                limit(Rejection::DeltaTooLarge { max: 5 })
            )]
        );
    }

    #[test]
    fn margin_checked_up_front() {
        let r = review_with(
            &decision(&[(core(3), -18)], &[]),
            &knobs_with_core3(-15),
            &[],
            &core3_failed_at_minus_20(),
        );
        assert!(r.accepted.is_empty());
        assert_eq!(r.rejected, vec![action(core(3), -18, margin_at_minus_20())]);
    }

    #[test]
    fn mark_done_at_lkg_inside_new_margin_rejected() {
        let r = review_with(
            &decision(&[], &[(core(3), -18)]),
            &knobs_with_core3(-18),
            &[],
            &core3_failed_at_minus_20(),
        );
        assert!(r.done.is_empty());
        assert_eq!(r.rejected, vec![marked(core(3), -18, margin_at_minus_20())]);
    }

    #[test]
    fn mark_done_at_lkg_skips_change_rules() {
        // The delta from `current` would be too large for an action.
        let mut k = knobs();
        k[3].lkg = -18;
        let d = decision(&[], &[(core(3), -18)]);
        assert_eq!(review(&d, &k).done, d.mark_done);
    }

    #[test]
    fn mark_done_new_value_gets_full_check() {
        let r = review(&decision(&[], &[(core(3), -8)]), &knobs());
        assert_eq!(
            r.rejected,
            vec![marked(
                core(3),
                -8,
                limit(Rejection::DeltaTooLarge { max: 5 })
            )]
        );
    }

    #[test]
    fn action_on_done_knob_rejected() {
        let r = review_with(
            &decision(&[(core(0), -3)], &[(core(1), 0)]),
            &knobs(),
            &[core(0), core(1)],
            &BTreeMap::new(),
        );
        assert!(r.accepted.is_empty() && r.done.is_empty());
        assert_eq!(
            r.rejected,
            vec![
                action(core(0), -3, RejectReason::AlreadyDone),
                marked(core(1), 0, RejectReason::AlreadyDone),
            ]
        );
    }

    #[test]
    fn action_outside_phase_rejected() {
        let d = decision(&[(core(2), -41)], &[(core(4), 0)]);
        let r = check_decision(
            &d,
            &knobs(),
            Goal::CoolPerformance,
            &[core(0)],
            &[],
            &BTreeMap::new(),
            ungated().into(),
        );
        assert_eq!(
            r.rejected,
            vec![
                action(core(2), -41, RejectReason::NotInPhase),
                marked(core(4), 0, RejectReason::NotInPhase),
            ]
        );
    }

    #[test]
    fn next_consult_out_of_range_reported() {
        for bad in [2, 361, u32::MAX] {
            let mut d = decision(&[], &[]);
            d.next_consult_minutes = Some(bad);
            let r = review(&d, &knobs());
            assert_eq!(r.next_consult_minutes, None);
            assert_eq!(
                r.rejected,
                vec![Rejected::NextConsult {
                    value: bad,
                    min: 5,
                    max: 360,
                }]
            );
        }
        for good in [5, 360] {
            let mut d = decision(&[], &[]);
            d.next_consult_minutes = Some(good);
            assert_eq!(review(&d, &knobs()).next_consult_minutes, Some(good));
        }
    }

    #[test]
    fn rejected_wire_form_round_trips() {
        let value = action(core(3), -18, margin_at_minus_20());
        let json = serde_json::to_value(&value).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "action",
                "knob": "cpu.co.core3",
                "value": -18,
                "reason": {
                    "why": "limit",
                    "rejection": {
                        "reason": "margin_too_small",
                        "failed_at": -20,
                        "min_margin_steps": 3,
                    },
                },
            })
        );
        for value in [
            value,
            marked(core(1), 0, RejectReason::AlreadyDone),
            Rejected::NextConsult {
                value: 2,
                min: 5,
                max: 360,
            },
            Rejected::PlanRevision {
                issues: vec!["x".into()],
            },
        ] {
            let json = serde_json::to_string(&value).unwrap();
            assert_eq!(serde_json::from_str::<Rejected>(&json).unwrap(), value);
        }
    }

    #[test]
    fn a_cooling_knob_at_factory_passes_the_margin_rule() {
        let mut fan = co_state(0);
        fan.spec.factory_on_overheat = true;
        let failures = BTreeMap::from([(core(0), vec![-1])]);
        let at = |value| {
            review_with(
                &decision(&[(core(0), value)], &[]),
                std::slice::from_ref(&fan),
                &[],
                &failures,
            )
        };
        assert_eq!(at(0).accepted.len(), 1);
        assert_eq!(at(-1).accepted.len(), 0);
        let finished = review_with(
            &decision(&[], &[(core(0), 0)]),
            std::slice::from_ref(&fan),
            &[],
            &failures,
        );
        assert!(finished.rejected.is_empty(), "{:?}", finished.rejected);
    }

    /// The limits on raising boost and, on real hardware, on undervolting
    /// while the user works.
    mod boost_gate {
        use super::*;

        const LIMIT: &str = "cpu.boost_limit_mhz";

        fn gate(test_mode: TestMode, plateau: bool, real_hardware: bool) -> BoostGate {
            BoostGate {
                test_mode,
                plateau,
                real_hardware,
            }
        }

        /// Reviews `d` under `highest_performance` with every knob allowed.
        fn gated(d: &Decision, knobs: &[KnobState], gate: BoostGate) -> DecisionReview {
            let allowed: Vec<KnobId> = knobs.iter().map(|k| k.spec.id.clone()).collect();
            check_decision(
                d,
                knobs,
                Goal::HighestPerformance,
                &allowed,
                &[],
                &BTreeMap::new(),
                gate.into(),
            )
        }

        /// `knobs()` with the boost knob called `name`.
        fn knobs_with_boost_named(name: &str) -> Vec<KnobState> {
            let mut v = knobs();
            v[8].spec.id = id(name);
            v
        }

        fn boost_plan(name: &str, goal: Goal, kind: PatternKind) -> Plan {
            let mut p = plan();
            p.goal = goal;
            p.phases[0].knobs = vec![id(name)];
            p.phases[0].test.patterns = vec![pattern(kind, CoreSelector::One(0), 5)];
            p
        }

        #[test]
        fn boost_phase_needs_single_core_light() {
            for name in [BOOST, LIMIT] {
                let knobs = knobs_with_boost_named(name);
                for kind in [PatternKind::Idle, PatternKind::CpuSingleCoreHeavy] {
                    let p = boost_plan(name, Goal::HighestPerformance, kind);
                    assert_eq!(
                        check_plan(&p, &knobs, Goal::HighestPerformance, TestMode::IdleOnly),
                        Err(vec![PlanIssue::BoostWithoutSingleCoreLight {
                            phase: "p1".into()
                        }]),
                        "{name} {kind:?}"
                    );
                }
            }
            assert_eq!(
                PlanIssue::BoostWithoutSingleCoreLight { phase: "p1".into() }.describe(),
                "Phase \"p1\" lists a boost knob but has no `cpu_single_core_light` pattern."
            );
        }

        #[test]
        fn boost_phase_ok_with_single_core_light() {
            for name in [BOOST, LIMIT] {
                let p = boost_plan(
                    name,
                    Goal::HighestPerformance,
                    PatternKind::CpuSingleCoreLight,
                );
                let knobs = knobs_with_boost_named(name);
                assert_eq!(
                    check_plan(&p, &knobs, Goal::HighestPerformance, TestMode::IdleOnly),
                    Ok(())
                );
            }
            // Outside `highest_performance` boost cannot go above factory
            // anyway.
            let p = boost_plan(BOOST, Goal::CoolPerformance, PatternKind::Idle);
            assert_eq!(check(&p), Ok(()));
        }

        #[test]
        fn boost_raise_rejected_in_normal_use() {
            for name in [BOOST, LIMIT] {
                let knobs = knobs_with_boost_named(name);
                let d = decision(&[(id(name), 50)], &[]);
                let r = gated(&d, &knobs, gate(TestMode::NormalUse, false, false));
                assert_eq!(
                    r.rejected,
                    vec![action(id(name), 50, RejectReason::BoostNeedsTestLoad)],
                    "{name}"
                );
                let r = gated(&d, &knobs, gate(TestMode::IdleOnly, false, true));
                assert_eq!(r.accepted, d.actions, "{name}");
            }
        }

        #[test]
        fn lowering_boost_needs_no_test_load() {
            let mut knobs = knobs();
            knobs[8].lkg = 50;
            knobs[8].current = 50;
            for value in [0, 25, 50] {
                let d = decision(&[(id(BOOST), value)], &[]);
                let r = gated(&d, &knobs, gate(TestMode::NormalUse, true, true));
                assert_eq!(r.accepted, d.actions, "{value}");
            }
        }

        #[test]
        fn lowered_boost_comes_back_to_factory() {
            let mut knobs = knobs_with_boost_named(LIMIT);
            let boost = &mut knobs[8];
            boost.spec.safe_min = 4000;
            boost.spec.safe_max = 6500;
            boost.factory = 5550;
            boost.current = 4000;
            boost.lkg = 4000;
            let d = decision(&[(id(LIMIT), 5550)], &[]);
            for mode in [TestMode::NormalUse, TestMode::IdleOnly] {
                let r = check_decision(
                    &d,
                    &knobs,
                    Goal::CoolQuiet,
                    &[id(LIMIT)],
                    &[],
                    &BTreeMap::new(),
                    gate(mode, true, true).into(),
                );
                assert_eq!(r.accepted, d.actions, "{mode:?} {:?}", r.rejected);
            }
        }

        #[test]
        fn boost_raise_rejected_on_plateau() {
            let d = decision(&[(id(BOOST), 25)], &[]);
            let r = gated(&d, &knobs(), gate(TestMode::IdleOnly, true, false));
            assert_eq!(
                r.rejected,
                vec![action(id(BOOST), 25, RejectReason::BoostPlateau)]
            );
        }

        /// A new final value is tried like an action; the kept one is not.
        #[test]
        fn boost_gate_covers_a_new_final_value() {
            let d = decision(&[], &[(id(BOOST), 25)]);
            let r = gated(&d, &knobs(), gate(TestMode::IdleOnly, true, false));
            assert_eq!(
                r.rejected,
                vec![marked(id(BOOST), 25, RejectReason::BoostPlateau)]
            );
            let kept = decision(&[], &[(id(BOOST), 0), (core(0), 0)]);
            let mut knobs = knobs();
            knobs[0].current = 5;
            let r = gated(&kept, &knobs, gate(TestMode::NormalUse, true, true));
            assert_eq!(r.done, kept.mark_done);
        }

        #[test]
        fn co_away_rejected_in_normal_use_on_real_hardware() {
            let d = decision(&[(core(3), -15)], &[]);
            let knobs = knobs_with_core3(-10);
            let r = gated(&d, &knobs, gate(TestMode::NormalUse, false, true));
            assert_eq!(
                r.rejected,
                vec![action(core(3), -15, RejectReason::CoNeedsTestLoad)]
            );
            let r = gated(&d, &knobs, gate(TestMode::IdleOnly, false, true));
            assert_eq!(r.accepted, d.actions);
        }

        #[test]
        fn co_toward_stability_allowed_in_normal_use() {
            let d = decision(&[(core(3), -5)], &[]);
            let knobs = knobs_with_core3(-10);
            let r = gated(&d, &knobs, gate(TestMode::NormalUse, false, true));
            assert_eq!(r.accepted, d.actions);
        }

        #[test]
        fn simulator_normal_use_co_unchanged() {
            let d = decision(&[(core(3), -15)], &[]);
            let knobs = knobs_with_core3(-10);
            let r = gated(&d, &knobs, gate(TestMode::NormalUse, false, false));
            assert_eq!(r.accepted, d.actions);
        }

        /// A saved session may still hold the name the refusal had before.
        #[test]
        fn earlier_co_refusal_name_still_loads() {
            let old = r#"{"why":"real_hardware_normal_co_away_from_stability"}"#;
            assert_eq!(
                serde_json::from_str::<RejectReason>(old).unwrap(),
                RejectReason::CoNeedsTestLoad
            );
        }

        #[test]
        fn layout_cores_decide_without_co_knobs() {
            assert_eq!(cores_of(Some(8), 0), 8);
            assert_eq!(cores_of(Some(6), 8), 6);
            assert_eq!(cores_of(None, 8), 8);
            assert_eq!(cores_of(Some(0), 4), 4);

            let boost_only: Vec<KnobState> = knobs()
                .into_iter()
                .filter(|k| k.spec.id.as_str() == BOOST)
                .collect();
            let mut p = plan_over_boost();
            p.phases[0].test.patterns = vec![pattern(
                PatternKind::CpuSingleCoreLight,
                CoreSelector::One(7),
                1,
            )];
            assert!(
                check_plan_with_cores(
                    &p,
                    &boost_only,
                    Some(8),
                    Goal::CoolPerformance,
                    TestMode::IdleOnly
                )
                .is_ok()
            );
            p.phases[0].test.patterns = vec![pattern(
                PatternKind::CpuSingleCoreLight,
                CoreSelector::One(8),
                1,
            )];
            assert_eq!(
                check_plan_with_cores(
                    &p,
                    &boost_only,
                    Some(8),
                    Goal::CoolPerformance,
                    TestMode::IdleOnly
                ),
                Err(vec![PlanIssue::CoreOutOfRange {
                    phase: "p1".into(),
                    core: 8,
                    cores: 8,
                }])
            );
            p.phases[0].test.patterns = vec![pattern(
                PatternKind::CpuSingleCoreLight,
                CoreSelector::Each,
                61,
            )];
            assert_eq!(
                check_plan_with_cores(
                    &p,
                    &boost_only,
                    Some(8),
                    Goal::CoolPerformance,
                    TestMode::IdleOnly
                ),
                Err(vec![PlanIssue::TrialTooLong {
                    phase: "p1".into(),
                    minutes: 488,
                    max: MAX_TRIAL_MINUTES,
                }])
            );
        }
    }
}
