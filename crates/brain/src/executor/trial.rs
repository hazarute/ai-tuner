//! One trial of a candidate setting: putting it on the hardware and running
//! the tests of its phase on it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{
    ConsultReason, Known, NotRunReason, RejectReason, Rejected, TrialOutcome, TrialRecord,
    WindowSummary, core_count, cores_of, is_boost_knob, raises_boost,
};
use aituner_platform::PhysicalCore;
use aituner_schema::limits::{check_margin, is_cpu_limit, moved_away};
use aituner_schema::{
    ApiError, CoreSelector, Goal, KnobChange, KnobId, KnobState, MetricId, PatternKind, Phase,
    PhaseTest, Plan, Rejection, Sampling, Stage, TestMode, WaitReason,
};
use tokio::time::MissedTickBehavior;

use super::consult::count_rejected;
use super::deaths::LoadOf;
use super::model::{Blocked, Hold};
use super::plan::IdleWait;
use super::progress::{Needs, knob_values};
use super::recheck::PHASE_ID as RETEST_PHASE;
use super::reconcile::Reconciled;
use super::slot::Start;
use super::trial_use::base_of;
use super::{
    Executor, GPU_POWER_LIMIT, MachineCrashed, add_reason, blameable_kept, brake_refusal,
    is_brake_reason, is_ceiling, is_limit_trial,
};
use crate::bench::{BenchError, BenchRun, CancelToken, Interrupt, Observation};
use crate::hwd_client::{HwdClient, HwdError};
use crate::idle_gate::IdleHold;
use crate::pace::USE_TABLE;
use crate::store::{LimitAttempt, PendingTrial, Session, co_core_of, co_cores_of, lacking_of};

/// How often in a row a trial is begun again after the user came back. One in
/// the slot goes on after it; the model or the user is told.
pub(super) const MAX_INTERRUPTIONS: u32 = 3;
/// Trials in a row that could not be carried out before the next
/// consultation waits for its time.
pub(super) const MAX_BROKEN_TRIALS: u32 = 3;

/// How often the model is asked at once over limit attempts that could not be
/// carried out, whatever their values: a decision can put another value in the
/// place of the waiting trial, and its count starts anew.
const MAX_LIMIT_BREAK_ASKS: u32 = 4;

/// Watches for the daemon taking the candidate back and then cancels the run
/// with [`Interrupt::HwdReverted`]. Looks every `every`, which must not be
/// zero, in real time. A daemon that does not answer has not taken anything
/// back.
pub async fn watch_revert(hwd: Arc<dyn HwdClient>, every: Duration, cancel: CancelToken) {
    let mut ticks = tokio::time::interval(every);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if let Ok(status) = hwd.status().await
            && !status.candidate_active
        {
            cancel.cancel(Interrupt::HwdReverted);
            return;
        }
    }
}

/// The runs the patterns of a phase take, in order. A pattern for a single
/// core runs once on every core it names, on that core's first logical CPU.
///
/// Core `n` is the one of the knob `cpu.co.core{n}` and `cores[n]`: the daemon
/// and the brain read the same CPU layout, sort its cores by package and core
/// id and number them by position. A core that is not there is left out, so
/// the result may be empty.
pub fn expand(
    test: &PhaseTest,
    phase_id: &str,
    sampling: &Sampling,
    knob_cores: u32,
    cores: &[PhysicalCore],
    load: bool,
) -> Vec<BenchRun> {
    let cpu_of = |n: u32| {
        let cpu = first_cpu(cores, n);
        if cpu.is_none() {
            eprintln!("brain: phase {phase_id:?}: there is no core {n} to test");
        }
        cpu
    };
    let layout_cores = (!cores.is_empty()).then(|| u32::try_from(cores.len()).unwrap_or(u32::MAX));
    let core_total = cores_of(layout_cores, knob_cores);
    let mut runs = Vec::new();
    for pattern in &test.patterns {
        let cpus: Vec<Option<u32>> = match (pattern.kind, pattern.core) {
            (PatternKind::CpuAllCoreHeavy | PatternKind::Idle, _) => vec![None],
            (_, CoreSelector::All | CoreSelector::Each) => {
                (0..core_total).filter_map(cpu_of).map(Some).collect()
            }
            (_, CoreSelector::One(n)) => cpu_of(n).map(Some).into_iter().collect(),
        };
        runs.extend(cpus.into_iter().map(|cpu| BenchRun {
            phase_id: phase_id.to_owned(),
            kind: pattern.kind,
            cpu,
            period_ms: pattern.period_ms,
            duration: Duration::from_secs(u64::from(pattern.minutes) * 60),
            sampling: Duration::from_secs(sampling.interval_s.max(1).into()),
            metrics: sampling.metrics.clone(),
            load,
        }));
    }
    runs
}

/// The first logical CPU of core `n`, if there is such a core.
pub(super) fn first_cpu(cores: &[PhysicalCore], n: u32) -> Option<u32> {
    let core = usize::try_from(n).ok().and_then(|n| cores.get(n));
    core.and_then(|core| core.logical_cpus.first().copied())
}

/// Whether `changes` touches the knob of a core that a single-core pattern of
/// `test` is meant for and none of `runs` is on. Its value would be kept
/// without ever having been tried.
fn misses_a_core(
    test: &PhaseTest,
    runs: &[BenchRun],
    cores: &[PhysicalCore],
    changes: &[KnobChange],
) -> bool {
    changes
        .iter()
        .filter_map(|c| co_core_of(&c.knob))
        .any(|n: u32| {
            let meant = test.patterns.iter().any(|p| {
                let single = !matches!(p.kind, PatternKind::CpuAllCoreHeavy | PatternKind::Idle);
                single && !matches!(p.core, CoreSelector::One(other) if other != n)
            });
            let cpu = first_cpu(cores, n);
            meant && !runs.iter().any(|r| r.cpu.is_some() && r.cpu == cpu)
        })
}

/// Whether `run` puts a working load on core `n`: a single-core load pinned
/// to its first logical CPU, or the all-core load.
fn loads_core(run: &BenchRun, n: u32, cores: &[PhysicalCore]) -> bool {
    run.load
        && match (run.kind, run.cpu) {
            (PatternKind::Idle, _) => false,
            (PatternKind::CpuAllCoreHeavy, None) => true,
            (_, Some(cpu)) => first_cpu(cores, n) == Some(cpu),
            (_, None) => false,
        }
}

/// Whether, for every curve-optimizer core that `changes` touch, one of
/// `runs` puts a working load on it. A value that was tried with the load on
/// another core was not tried.
pub(super) fn loads_every_tuned_core(
    changes: &[KnobChange],
    runs: &[BenchRun],
    cores: &[PhysicalCore],
) -> bool {
    changes
        .iter()
        .filter_map(|change| co_core_of(&change.knob))
        .all(|n| runs.iter().any(|run| loads_core(run, n, cores)))
}

/// The phase whose tests a trial of `changes` runs: the current one, or
/// while monitoring the last phase that has one of their knobs (the last
/// phase if none has). A limit trial of the slot (`slot`) runs where its limit
/// knobs are, wherever the session stands. The decision and the run both
/// choose by this, so they look at the same phase.
pub(super) fn trial_phase<'a>(
    plan: &'a Plan,
    phase_index: usize,
    changes: &[KnobChange],
    slot: bool,
) -> Option<&'a Phase> {
    let has_limit = |phase: &Phase| {
        changes
            .iter()
            .any(|c| is_ceiling(&c.knob) && phase.knobs.contains(&c.knob))
    };
    let current = plan.phases.get(phase_index);
    if slot
        && !current.is_some_and(has_limit)
        && let Some(found) = plan.phases.iter().rev().find(|p| has_limit(p))
    {
        return Some(found);
    }
    current.or_else(|| {
        let touches = |of: &[KnobId]| changes.iter().any(|c| of.contains(&c.knob));
        let found = plan.phases.iter().rev().find(|p| touches(&p.knobs));
        found.or(plan.phases.last())
    })
}

/// The values of `changes` that a trial of them cannot test, each with the
/// reason the model is told. The one check made at the decision and again
/// before the apply, so that both refuse the same values for the same
/// reasons:
/// - while monitoring, a trial runs the tests of one phase ([`trial_phase`]):
///   a value of a knob that phase does not have is refused;
/// - in idle-only mode, or in normal use when a use source exists, a
///   curve-optimizer value for a core that the brain's layout of the processor
///   lacks is refused; in idle-only mode, one that none of that phase's loads
///   puts work on is refused as well.
pub(super) fn untestable(
    phase: &Phase,
    monitoring: bool,
    test_mode: TestMode,
    changes: &[KnobChange],
    knobs: &[KnobState],
    cores: &[PhysicalCore],
    per_core_use: bool,
) -> Vec<(KnobChange, RejectReason)> {
    let loads = expand(
        &phase.test,
        &phase.id,
        &phase.sampling,
        core_count(knobs),
        cores,
        true,
    );
    changes
        .iter()
        .filter_map(|change| {
            let core = co_core_of(&change.knob)
                .filter(|_| test_mode == TestMode::IdleOnly || per_core_use);
            let reason = if monitoring && !phase.knobs.contains(&change.knob) {
                RejectReason::AnotherPhase
            } else if core.is_some_and(|n| first_cpu(cores, n).is_none()) {
                // No plan can change that: the model is told to stop.
                RejectReason::CannotLoadCore
            } else if test_mode == TestMode::IdleOnly
                && core.is_some_and(|n| !loads.iter().any(|run| loads_core(run, n, cores)))
            {
                RejectReason::NoLoadOnCore
            } else {
                return None;
            };
            Some((change.clone(), reason))
        })
        .collect()
}

/// The length of the light load that test now adds on a tuned core that the
/// phase does not load.
const COVERING_LOAD: Duration = Duration::from_secs(60);

/// The metric holding the clock of the core that `cpu` belongs to.
fn clock_metric(cpu: u32, cores: &[PhysicalCore]) -> Option<MetricId> {
    let core = cores.iter().find(|core| core.logical_cpus.contains(&cpu))?;
    format!("cpu.core{}.freq_mhz", core.index).parse().ok()
}

/// The clock the core under a single light load reached, by the 95th
/// percentile of its readings. `None` for any other window, and where that
/// clock was not read.
fn reached_mhz(window: &WindowSummary, cores: &[PhysicalCore]) -> Option<i32> {
    if window.pattern != PatternKind::CpuSingleCoreLight || !window.load {
        return None;
    }
    let metric = clock_metric(window.cpu?, cores)?;
    let read = window.metrics.iter().find(|m| m.metric == metric)?;
    (read.p95.is_finite() && read.p95 > 0.0).then(|| read.p95.round() as i32)
}

/// Why real hardware does not take `value` for the boost knob in `state`.
/// Nothing but one step up from the kept value, under `highest_performance` and
/// tested with a single core under a light load, raises it above factory.
fn real_boost_refusal(
    session: &Session,
    state: &KnobState,
    value: i32,
    single_light: bool,
) -> Option<RejectReason> {
    if !raises_boost(state.factory, state.current.min(state.lkg), value) {
        return None;
    }
    // Where the hardware does not hold the kept value, as after it was
    // lowered by hand, there is nothing to step from.
    if session.goal != Goal::HighestPerformance || state.current != state.lkg {
        Some(RejectReason::RealHardwareAutomaticBoostIncrease)
    } else if session.test_mode != TestMode::IdleOnly {
        Some(RejectReason::BoostNeedsTestLoad)
    } else if session.boost_plateau {
        Some(RejectReason::BoostPlateau)
    } else if !single_light {
        Some(RejectReason::BoostNeedsTestLoad)
    } else {
        None
    }
}

/// Whether somebody lowered the CPU limit in `state` since `trial` was decided
/// and `value` would raise it again.
pub(super) fn lowered_since_decided(trial: &PendingTrial, state: &KnobState, value: i32) -> bool {
    let id = &state.spec.id;
    is_cpu_limit(id)
        && trial.base.get(id).is_some_and(|&base| state.lkg < base)
        && value > state.lkg
}

/// A candidate on the hardware.
#[derive(Clone, Copy)]
pub(super) struct Attempt<'a> {
    pub(super) trial: &'a PendingTrial,
    /// The knobs as they were before it was applied.
    pub(super) knobs: &'a [KnobState],
    /// The time just before it was applied.
    pub(super) applied_ms: u64,
    /// What the run made on it now asks of the user's absence.
    pub(super) needs: Needs,
}

/// The kept values and the factory values that a failure of a limit trial of
/// `changes` over `knobs` is judged by.
pub(super) fn limits_before(
    changes: &[KnobChange],
    knobs: &[KnobState],
) -> (Vec<KnobChange>, BTreeMap<KnobId, i32>) {
    let factory = |c: &KnobChange| {
        let state = knobs.iter().find(|k| k.spec.id == c.knob)?;
        Some((c.knob.clone(), state.factory))
    };
    (
        blameable_kept(knobs),
        changes.iter().filter_map(factory).collect(),
    )
}

/// Why the changes are not on the hardware, as far as there is something
/// left to wait for.
pub(super) enum NotApplied {
    /// The answer of the daemon has been dealt with.
    Settled,
    /// The computer is on its way to sleep.
    Sleeping,
    Blocked(Blocked),
}

impl Executor {
    /// The current phase. While monitoring it is the last one with one of
    /// `changes`' knobs.
    pub(super) fn phase_for(&self, changes: &[KnobChange]) -> Option<&Phase> {
        let session = self.session.as_ref()?;
        let slot = self.running_limit_trial();
        trial_phase(session.plan.as_ref()?, session.phase_index, changes, slot)
    }

    /// The changes that this attempt must put a test on: in an idle test,
    /// already-proven Curve Optimizer cores are left out.
    fn changes_to_test(&self, trial: &PendingTrial) -> Vec<KnobChange> {
        if !trial.idle_test {
            return trial.changes.clone();
        }
        let lacking = lacking_of(trial);
        trial
            .changes
            .iter()
            .filter(|c| co_core_of(&c.knob).is_none_or(|n| lacking.contains(&n)))
            .cloned()
            .collect()
    }

    /// Runs for an idle test: each Curve Optimizer core in `changes` gets the
    /// phase's single-core patterns pinned to its first logical CPU, or a
    /// `CpuSingleCoreHeavy` fallback for `max(idle_test_min_minutes, trial_minutes)`.
    fn idle_test_runs(&self, changes: &[KnobChange], knobs: &[KnobState]) -> Vec<BenchRun> {
        let Some(phase) = self.phase_for(changes) else {
            return Vec::new();
        };
        let all_loads = expand(
            &phase.test,
            &phase.id,
            &phase.sampling,
            core_count(knobs),
            &self.cores,
            true,
        );
        let normal_total: Duration = expand(
            &phase.test,
            &phase.id,
            &phase.sampling,
            core_count(knobs),
            &self.cores,
            false,
        )
        .iter()
        .map(|r| r.duration)
        .sum();
        let trial_minutes = normal_total.as_secs().div_ceil(60);
        let fallback_minutes = trial_minutes.max(u64::from(USE_TABLE.idle_test_min_minutes));
        let mut runs = Vec::new();
        for core in co_cores_of(changes) {
            let Some(cpu) = first_cpu(&self.cores, core) else {
                continue;
            };
            let mut matched: Vec<BenchRun> = all_loads
                .iter()
                .filter(|r| {
                    !matches!(r.kind, PatternKind::CpuAllCoreHeavy | PatternKind::Idle)
                        && r.cpu == Some(cpu)
                })
                .cloned()
                .collect();
            if matched.is_empty() {
                matched.push(BenchRun {
                    phase_id: phase.id.clone(),
                    kind: PatternKind::CpuSingleCoreHeavy,
                    cpu: Some(cpu),
                    period_ms: None,
                    duration: Duration::from_secs(fallback_minutes * 60),
                    sampling: Duration::from_secs(phase.sampling.interval_s.max(1).into()),
                    metrics: phase.sampling.metrics.clone(),
                    load: true,
                });
            }
            runs.extend(matched);
        }
        runs
    }

    /// The runs that test `changes`: those of their phase, and what the
    /// program adds to them.
    pub(super) fn phase_runs(&self, changes: &[KnobChange], knobs: &[KnobState]) -> Vec<BenchRun> {
        self.all_runs(self.planned_runs(changes, knobs), changes)
    }

    /// The runs of the plan with what a trial of `changes` needs besides.
    fn all_runs(&self, planned: Vec<BenchRun>, changes: &[KnobChange]) -> Vec<BenchRun> {
        let mut runs = self.with_proof(planned, changes);
        if !self.is_idle_test() && changes.iter().any(|c| is_boost_knob(&c.knob)) {
            // A boost step is judged by the clock of the tested core, whatever
            // metrics the plan names. An empty list samples all of them.
            let light = runs
                .iter_mut()
                .filter(|r| r.kind == PatternKind::CpuSingleCoreLight && !r.metrics.is_empty());
            for run in light {
                if let Some(metric) = run.cpu.and_then(|cpu| clock_metric(cpu, &self.cores))
                    && !run.metrics.contains(&metric)
                {
                    run.metrics.push(metric);
                }
            }
        }
        runs
    }

    /// The runs of the phase that `changes` belong to, as the plan has them.
    fn planned_runs(&self, changes: &[KnobChange], knobs: &[KnobState]) -> Vec<BenchRun> {
        if self.is_idle_test() {
            return self.idle_test_runs(changes, knobs);
        }
        let Some(session) = &self.session else {
            return Vec::new();
        };
        let Some(phase) = self.phase_for(changes) else {
            return Vec::new();
        };
        let slot = self.running_limit_trial();
        // A test that only loads can carry out: one the user asked for in
        // normal use, and every limit trial of the slot.
        let asked_for = self.test_now && session.test_mode != TestMode::IdleOnly;
        let mut runs = expand(
            &phase.test,
            &phase.id,
            &phase.sampling,
            core_count(knobs),
            &self.cores,
            // A synthetic load only while the user is away, or when the user
            // asks for the test.
            slot || session.test_mode == TestMode::IdleOnly || self.test_now,
        );
        if slot || asked_for {
            // A load that does no work shows nothing: only the patterns that
            // work are run. A phase that has none is tested with the
            // heaviest load for the minutes it asks for, or, for a limit
            // trial, with the runs that measure its speed.
            let asked: Duration = runs.iter().map(|run| run.duration).sum();
            runs.retain(|run| run.kind != PatternKind::Idle);
            if runs.is_empty() && !slot && !asked.is_zero() {
                runs.push(BenchRun {
                    phase_id: phase.id.clone(),
                    kind: PatternKind::CpuAllCoreHeavy,
                    cpu: None,
                    period_ms: None,
                    duration: asked,
                    sampling: Duration::from_secs(phase.sampling.interval_s.max(1).into()),
                    metrics: phase.sampling.metrics.clone(),
                    load: true,
                });
            }
        }
        if asked_for || slot && session.test_mode != TestMode::IdleOnly {
            // Every tuned core gets a working load: a light one on a core that
            // the phase leaves out.
            for core in changes.iter().filter_map(|c| co_core_of(&c.knob)) {
                if runs.iter().any(|run| loads_core(run, core, &self.cores)) {
                    continue;
                }
                if let Some(cpu) = first_cpu(&self.cores, core) {
                    runs.push(BenchRun {
                        phase_id: phase.id.clone(),
                        kind: PatternKind::CpuSingleCoreLight,
                        cpu: Some(cpu),
                        period_ms: None,
                        duration: COVERING_LOAD,
                        sampling: Duration::from_secs(phase.sampling.interval_s.max(1).into()),
                        metrics: phase.sampling.metrics.clone(),
                        load: true,
                    });
                }
            }
        }
        runs
    }

    /// Tries the pending changes: every run of the phase on them, then they
    /// are kept.
    pub(super) async fn run_trial(
        &mut self,
        mut candidate_active: bool,
    ) -> Result<(), MachineCrashed> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        let Some(trial) = session.trial.clone() else {
            return Ok(());
        };
        let idle_only = session.test_mode == TestMode::IdleOnly;
        let idle_test = trial.idle_test;
        // A limit trial of the slot runs under the program's loads: while the
        // user is away, or at once when the user asked for it.
        let slot = self.is_slot_trial(&trial);
        if slot && self.may_start() != Start::Now {
            self.return_to_slot();
            return Ok(());
        }
        let keeps = self.keeps_progress(&trial);
        let gated = if slot {
            !self.test_now
        } else {
            idle_only || idle_test
        };
        let monitoring = self.is_monitoring();
        if idle_only && !slot && self.gate.is_none() {
            self.hold_back(Blocked::until_command(WaitReason::IdleUnsupported))
                .await;
            return Ok(());
        }
        let mut knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return Ok(());
            }
        };
        self.refresh_missing_knobs(&knobs);
        if self.misses_knob(&trial.changes, &knobs) {
            self.leave_for_knob().await;
            return Ok(());
        }
        // The step's own look at old trials needed the knobs, and may not
        // have got them.
        if self.sort_pending_limit_trial(&knobs) {
            return Ok(());
        }
        // Also for a trial resumed after more failures became known.
        let failures = match self.store.failure_points() {
            Ok(failures) => failures,
            Err(e) => {
                eprintln!("brain: {e}");
                self.hold_back(self.bench_blocked()).await;
                return Ok(());
            }
        };
        let trials = match self.store.trials() {
            Ok(trials) => trials,
            Err(e) => {
                eprintln!("brain: {e}");
                self.hold_back(self.bench_blocked()).await;
                return Ok(());
            }
        };
        let refused: Vec<_> = trial
            .changes
            .iter()
            .filter_map(|change| {
                let failed_at = failures.get(&change.knob).map_or(&[][..], Vec::as_slice);
                let reason = match knobs.iter().find(|k| k.spec.id == change.knob) {
                    None => RejectReason::UnknownKnob,
                    Some(state) => {
                        let rejection =
                            check_margin(&state.spec, state.factory, change.value, failed_at)
                                .err()?;
                        RejectReason::Limit { rejection }
                    }
                };
                Some(refusal(change, reason))
            })
            .collect();
        if !refused.is_empty() {
            self.refuse_trial(refused);
            return Ok(());
        }
        // What the decision refused for want of a test, the run refuses too:
        // a trial saved before the decision checked it, or one whose plan
        // changed since.
        let untried = self
            .session
            .as_ref()
            .and_then(|session| {
                let plan = session.plan.as_ref()?;
                Some(untestable(
                    trial_phase(plan, session.phase_index, &trial.changes, slot)?,
                    plan.phases.get(session.phase_index).is_none(),
                    session.test_mode,
                    &trial.changes,
                    &knobs,
                    &self.cores,
                    self.use_meter.has_source(),
                ))
            })
            .unwrap_or_default();
        if !untried.is_empty() {
            let refused = untried
                .iter()
                .map(|(c, why)| refusal(c, why.clone()))
                .collect();
            self.refuse_trial(refused);
            return Ok(());
        }
        let tested_changes = self.changes_to_test(&trial);
        // Whether the plan tests these changes at all is asked of its own runs.
        let planned = self.planned_runs(&tested_changes, &knobs);
        let untested = self
            .phase_for(&trial.changes)
            .is_none_or(|phase| misses_a_core(&phase.test, &planned, &self.cores, &tested_changes));
        let unrun = planned.is_empty() && !(slot && self.phase_only_watches(&trial.changes));
        if unrun || untested {
            // What would not be tested may not pass.
            eprintln!("brain: the plan has no test for these changes");
            self.break_trial(ConsultReason::ErrorEvent, NotRunReason::NoTest);
            return Ok(());
        }
        if planned.iter().any(|run| run.load)
            && !loads_every_tuned_core(&tested_changes, &planned, &self.cores)
        {
            // Tried with the load on another core, a value was not tried.
            eprintln!("brain: no load of the plan is on a core these changes tune");
            if self.test_now {
                // The user asked: nothing was learnt, and nothing is refused.
                self.record_trials(&trial.changes, TrialOutcome::Untested);
                if self.real_hardware {
                    self.tell_untried(&trial, NotRunReason::NoTest, false);
                }
                self.leave_untried();
            } else {
                // The model is told why, as for any value its plan cannot test.
                let refused = tested_changes
                    .iter()
                    .filter(|c| {
                        co_core_of(&c.knob)
                            .is_some_and(|n| !planned.iter().any(|r| loads_core(r, n, &self.cores)))
                    })
                    .map(|c| refusal(c, RejectReason::NoLoadOnCore))
                    .collect();
                self.refuse_trial(refused);
            }
            return Ok(());
        }
        let single_light = planned
            .iter()
            .any(|r| r.kind == PatternKind::CpuSingleCoreLight && r.cpu.is_some());
        let mut runs = self.all_runs(planned, &tested_changes);
        self.trial_runs = (trial.changes.clone(), runs.clone());
        // Held until the candidate is kept or taken back.
        let hold = if gated {
            // In an idle test we never wait for the user to leave; in
            // idle-only mode a long wait must not block the looks at the log.
            let wait = if idle_test || slot {
                self.hold_for_idle_test("testing a candidate").await
            } else {
                let limit = match self.real_hardware {
                    true => Some(self.until_trial_waits_no_more()),
                    false => monitoring.then_some(self.cfg.monitor_interval),
                };
                self.wait_for_idle("testing a candidate", limit).await
            };
            let hold = match wait {
                IdleWait::Held(hold) => hold,
                IdleWait::Nothing => return Ok(()),
                IdleWait::TooLong if slot => {
                    self.return_to_slot();
                    return Ok(());
                }
                IdleWait::Failed if slot => {
                    self.return_to_slot();
                    // It is tried again and again, before any other work.
                    self.hold_back(self.bench_blocked()).await;
                    return Ok(());
                }
                IdleWait::TooLong | IdleWait::Failed if idle_test => {
                    self.back_to_deferred();
                    return Ok(());
                }
                IdleWait::Failed if !monitoring && !self.real_hardware => return Ok(()),
                IdleWait::Failed | IdleWait::TooLong => {
                    self.look_while_waiting().await;
                    return Ok(());
                }
            };
            // The wait can take long: what happened meanwhile comes first.
            match self.reconcile().await {
                Reconciled::Ready {
                    candidate_active: active,
                } => candidate_active = active,
                Reconciled::Stopped => return Ok(()),
                Reconciled::Blocked(blocked) => {
                    drop(hold);
                    self.wait(blocked).await;
                    return Ok(());
                }
            }
            if self.session.as_ref().and_then(|s| s.trial.as_ref()) != Some(&trial) {
                return Ok(());
            }
            // The one rule, asked again at the apply.
            if slot && self.may_start() != Start::Now {
                drop(hold);
                self.return_to_slot();
                return Ok(());
            }
            // Of two trials that could start now the limit trial goes first.
            if !slot && self.limit_trial_ready() {
                return Ok(());
            }
            if hold.cancel_token().reason().is_some() {
                drop(hold);
                if idle_test {
                    self.back_to_deferred();
                } else if slot {
                    self.return_to_slot();
                }
                // Also keeps a broken activity source from spinning.
                self.pause_and_look().await;
                return Ok(());
            }
            // A knob can go away during the wait too.
            knobs = match self.hwd.knobs().await {
                Ok(knobs) => knobs,
                Err(e) => {
                    drop(hold);
                    self.wait(self.hwd_blocked(&e)).await;
                    return Ok(());
                }
            };
            if self.misses_knob(&trial.changes, &knobs) {
                drop(hold);
                self.leave_for_knob().await;
                return Ok(());
            }
            Some(hold)
        } else {
            None
        };
        if self.inbox.is_pending() {
            return Ok(());
        }
        // The wait for the user can be long, and a verdict may have been
        // written meanwhile.
        match self.has_failed_exam() {
            Ok(false) => {}
            Ok(true) => {
                drop(hold);
                self.drop_trial_of_failed_model().await;
                return Ok(());
            }
            Err(blocked) => {
                drop(hold);
                self.hold_back(blocked).await;
                return Ok(());
            }
        }
        // Recheck the hardware classification and current values immediately
        // before applying, including trials restored from a saved session.
        let relevant = trial.changes.iter().any(|change| {
            is_cpu_limit(&change.knob)
                || (!idle_only && change.knob.as_str().starts_with("cpu.co.core"))
                || change.knob.as_str() == GPU_POWER_LIMIT
        });
        // Where the log stands before the apply.
        let mut logged = None;
        if relevant {
            let status = match self.hwd.status().await {
                Ok(status) => status,
                Err(e) => {
                    drop(hold);
                    self.wait(self.hwd_blocked(&e)).await;
                    return Ok(());
                }
            };
            self.real_hardware = status.real_hardware;
            logged = Some(status.last_event_seq);
            knobs = match self.hwd.knobs().await {
                Ok(knobs) => knobs,
                Err(e) => {
                    drop(hold);
                    self.wait(self.hwd_blocked(&e)).await;
                    return Ok(());
                }
            };
            self.refresh_missing_knobs(&knobs);
            if self.misses_knob(&trial.changes, &knobs) {
                drop(hold);
                self.leave_for_knob().await;
                return Ok(());
            }
            let mut refused = Vec::new();
            if status.real_hardware {
                refused.extend(trial.changes.iter().filter_map(|change| {
                    let boost = is_boost_knob(&change.knob);
                    let co = change.knob.as_str().starts_with("cpu.co.core");
                    if !is_cpu_limit(&change.knob) && (idle_only || !co) {
                        return None;
                    }
                    let Some(state) = knobs.iter().find(|state| state.spec.id == change.knob)
                    else {
                        return Some(refusal(change, RejectReason::UnknownKnob));
                    };
                    let reason = if lowered_since_decided(&trial, state, change.value) {
                        RejectReason::LoweredSinceDecided
                    } else if boost {
                        let session = self.session.as_ref()?;
                        real_boost_refusal(session, state, change.value, single_light)?
                    } else if co && moved_away(&state.spec, state.current, change.value) {
                        RejectReason::CoNeedsTestLoad
                    } else {
                        return None;
                    };
                    Some(refusal(change, reason))
                }));
            }
            // What was learnt since the decision, or is kept since.
            if let Some(known) = self.known_limits(&trials, trial.max_slowdown_pct) {
                refused.extend(trial.changes.iter().filter_map(|change| {
                    let reason = known.slow_refusal(&knobs, &trial.changes, change)?;
                    Some(refusal(change, reason))
                }));
            }
            if let Some(session) = self.session.as_ref() {
                for (change, reason) in
                    brake_refusal(session, status.real_hardware, &trial.changes, &knobs)
                {
                    refused.push(refusal(&change, reason));
                }
            }
            if !refused.is_empty() {
                drop(hold);
                self.refuse_trial(refused);
                return Ok(());
            }
            if slot && self.end_if_kept(&trial, &knobs, &trials) {
                drop(hold);
                return Ok(());
            }
            // A step above factory starts from a kept value that counts as
            // stable, which the daemon asks for too.
            let steps_up = trial.changes.iter().any(|change| {
                is_boost_knob(&change.knob)
                    && knobs.iter().any(|k| {
                        k.spec.id == change.knob && raises_boost(k.factory, k.lkg, change.value)
                    })
            });
            if steps_up && let Some(left) = status.lkg_stable_in_s {
                drop(hold);
                self.hold_back(Blocked {
                    reason: WaitReason::LkgSettling,
                    hold: Hold::For(Duration::from_secs(left.max(1))),
                })
                .await;
                return Ok(());
            }
        }
        if self.inbox.is_pending()
            || hold
                .as_ref()
                .is_some_and(|hold| hold.cancel_token().reason().is_some())
        {
            if idle_test && !self.inbox.is_pending() {
                drop(hold);
                self.back_to_deferred();
                self.pause_and_look().await;
            }
            return Ok(());
        }
        if candidate_active {
            drop(hold);
            self.hold_back(self.hwd_blocked(&HwdError::Api(ApiError::StateChanged)))
                .await;
            return Ok(());
        }
        self.publish(Stage::Testing, None);
        // A test the user asked for keeps the computer awake like one in
        // idle-only mode, without waiting for the user to be away.
        let awake = if self.test_now {
            self.keep_awake_for_test().await
        } else {
            None
        };
        // Taken before the look at the log, so that no time falls between.
        let applied_ms = self.clock.now_unix_ms();
        self.undisturbed_from = self.clock.awake_ms();
        if !self.clear_to_apply().await {
            return Ok(());
        }
        // Only now, with the log read and the values that are handed to the
        // daemon, can it be told what earlier runs are worth.
        let mut trial = trial;
        if keeps {
            let boot = self.bench.boot_id();
            trial
                .progress
                .hold_to(boot.as_deref(), &knob_values(&knobs));
            if let Some(pending) = self.session.as_mut().and_then(|s| s.trial.as_mut()) {
                pending.progress = trial.progress.clone();
            }
            // The attempt after a measurement of the reference is of its go.
            self.run_kept &= slot && self.go_reference.is_some();
        }
        let mut measured = self.known_cost(&trial);
        let measures = slot && measured.is_none();
        let reference = if measures {
            self.take_reference(&knobs)
        } else {
            None
        };
        if measures && reference.is_none() {
            let token = hold.as_ref().map(IdleHold::cancel_token);
            let waits = self
                .measure_reference(&knobs, &token.unwrap_or_default())
                .await?;
            // The computer may sleep while a daemon is waited for.
            drop(hold);
            drop(awake);
            if let Some(waits) = waits {
                self.wait_to_apply(waits).await;
            }
            return Ok(());
        }
        let limit_trial = is_limit_trial(&trial.changes, &knobs);
        let (limit_kept, limit_factory) = if limit_trial {
            limits_before(&trial.changes, &knobs)
        } else {
            Default::default()
        };
        // A raise next to a curve-optimizer value off factory tests that
        // value on its way.
        let (retest, retests_co) = if slot {
            self.raise_retest(&trial, &knobs)
        } else {
            (Vec::new(), false)
        };
        self.note_core_loads(&runs, &tested_changes);
        runs.extend(retest);
        self.trial_runs.1.clone_from(&runs);
        let runs = trial.progress.done.left_of(runs, |run| run);
        let mut trial = PendingTrial {
            // What is kept may have moved since the trial was decided.
            base: base_of(&trial, &knobs, self.real_hardware),
            applied_ms: Some(applied_ms),
            applied_boot: self.bench.boot_id(),
            limit_trial,
            limit_kept,
            limit_factory,
            retests_co,
            ..trial
        };
        let logged = logged.filter(|_| slot);
        if let Err(not_applied) = self.apply(&mut trial, &knobs, logged).await {
            drop(hold);
            self.wait_to_apply(not_applied).await;
            return Ok(());
        }

        let token = hold
            .as_ref()
            .map(IdleHold::cancel_token)
            .unwrap_or_default();
        // The highest clock a single core reached in these runs.
        let mut reached = trial.progress.reached_mhz;
        if let Some(reference) = &reference {
            measured = self
                .measure_candidate(&mut trial, &knobs, applied_ms, &token, reference)
                .await?;
            if measured.is_none() {
                return Ok(());
            }
        }
        // What use there was before these runs, to tell what use they had.
        let used_before = self.use_meter.counted();
        for (idx, run) in runs.iter().enumerate() {
            let on = Attempt {
                trial: &trial,
                knobs: &knobs,
                applied_ms,
                needs: Needs {
                    time: run.duration,
                    own: run.phase_id == RETEST_PHASE || self.is_proof(run, &tested_changes),
                },
            };
            // The user may have come back between two runs.
            if token.reason() == Some(Interrupt::UserReturned) {
                if idle_test {
                    self.defer_after_return(on).await;
                } else {
                    self.interrupt_trial(on).await;
                }
                return Ok(());
            }
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(());
            }
            let Some(speed) = self
                .run_pattern(on, run, &token, &mut reached, false)
                .await?
            else {
                return Ok(());
            };
            if keeps {
                self.keep_run(&mut trial, run, speed, reached);
                // Says how much of the trial is done.
                self.publish(Stage::Testing, None);
            }
            if idle_test
                && let Some(cpu) = run.cpu
                && let Some(core) = self
                    .cores
                    .iter()
                    .find(|c| c.logical_cpus.contains(&cpu))
                    .map(|c| c.index)
                && !runs[idx + 1..].iter().any(|r| r.cpu == Some(cpu))
            {
                if !self.idle_proven.contains(&core) {
                    self.idle_proven.push(core);
                }
                let remaining = self.remaining_lacking(&trial);
                // Do not persist an empty list before `keep()` promotes the trial.
                if !remaining.is_empty() {
                    let proven = co_cores_of(&trial.changes).len();
                    let proven = proven.saturating_sub(remaining.len());
                    trial.lacking_cores = Some(remaining.clone());
                    if let Some(pending) = self.session.as_mut().and_then(|s| s.trial.as_mut()) {
                        pending.lacking_cores = Some(remaining);
                    }
                    self.note_progress(&trial.changes, proven);
                    self.save();
                }
            }
        }
        let on = Attempt {
            trial: &trial,
            knobs: &knobs,
            applied_ms,
            needs: Needs::default(),
        };
        if !self.clear_of_errors(on).await {
            return Ok(());
        }
        // A command may have come while the log was read.
        if self.inbox.is_pending() {
            self.give_way(on).await;
            return Ok(());
        }
        // In normal use a trial passes only with use to judge it by. One of the
        // slot is judged by the program's own loads.
        let need = self.use_need(&trial, &runs);
        let waits = !keeps && self.trial_needs_use(&runs) && !self.used_enough(&need, &used_before);
        if waits
            && !self
                .wait_for_use(on, &runs, &used_before, &mut reached)
                .await?
        {
            return Ok(());
        }
        self.keep(trial, &knobs, reached, measured.as_ref()).await;
        Ok(())
    }

    /// Looks at the log since the last look, before anything goes on the
    /// hardware. `false` means nothing is applied: a command came, the trial
    /// is over because of an error, or the log cannot be read.
    async fn clear_to_apply(&mut self) -> bool {
        let Some(since) = self.session.as_ref().map(|s| s.last_check_ms) else {
            return false;
        };
        let began = self.clock.now_unix_ms();
        let read = self.bench.errors_since(since);
        match self.inbox.unless_command(read).await {
            None => false,
            Some(Ok(errors)) if errors.is_empty() => true,
            // Not the doing of values that were never applied.
            Some(Ok(errors)) => {
                self.end_before_apply(began, &errors).await;
                false
            }
            Some(Err(e)) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                self.void_progress();
                self.break_trial(ConsultReason::ErrorEvent, NotRunReason::LogUnreadable);
                false
            }
        }
    }

    /// Ends the pending trial over `errors` found in a look that began at
    /// `began`, before its values were applied.
    async fn end_before_apply(&mut self, began: u64, errors: &[aituner_platform::KernelError]) {
        // A limit trial may turn out to be to blame for what is logged late.
        self.return_to_slot();
        // As in a round of monitoring, whatever phase is open.
        let taken_up = self.take_up_errors(began, errors, None).await;
        self.end_waiting_trial(NotRunReason::ErrorLogged);
        if let Some(session) = &mut self.session {
            add_reason(&mut session.pending_reasons, ConsultReason::ErrorEvent);
        }
        if taken_up {
            let _ = self.settle_step_backs().await;
        }
    }

    /// A knob of the pending trial went away since the step looked: the trial
    /// is kept, and the next step goes on without it.
    async fn leave_for_knob(&mut self) {
        self.return_to_slot();
        // A knob that comes and goes must not keep the loop busy.
        self.pause_and_look().await;
    }

    /// A command comes first: the candidate goes and the trial is begun again
    /// after it. A stop takes the candidate back itself; a graceful close or
    /// start during an idle test puts the trial back to deferred as untested.
    pub(super) async fn give_way(&mut self, on: Attempt<'_>) {
        if self.is_idle_test() && !self.inbox.stop_queued() {
            self.defer_after_return(on).await;
            return;
        }
        if self.clear_of_errors(on).await && !self.inbox.stop_queued() {
            self.retire_attempt();
            self.revert_trial_candidate().await;
        }
    }

    /// One run while a candidate is on, cut short where the daemon takes that
    /// back or a stop comes.
    pub(super) async fn watched_run(
        &mut self,
        run: &BenchRun,
        of: LoadOf,
        token: &CancelToken,
        co_cores: &[u32],
        waiting_for_use: bool,
    ) -> Result<Observation, BenchError> {
        let Some(marked) = self.begin_load(run, of) else {
            return Err(BenchError::Task("the session cannot be saved".into()));
        };
        let watched = {
            let watcher = watch_revert(self.hwd.clone(), run.sampling, token.clone());
            let bench = &mut self.bench;
            let cancel = token.clone();
            async move {
                let mut running = std::pin::pin!(bench.run(marked, cancel));
                tokio::select! {
                    done = &mut running => done,
                    () = watcher => running.await,
                }
            }
        };
        // Without a load of ours the use of the computer is counted, and
        // goes with the window.
        let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
        let timed = meter.during(clock.as_ref(), run.load, run.duration, co_cores, watched);
        // A wait for use is cut short by the request to test now.
        let (result, spent) = if waiting_for_use {
            self.inbox.during_wait(token, timed).await
        } else {
            self.inbox.during_run(token, timed).await
        };
        // A crash of the computer writes nothing.
        let crashed = |seen: &Observation| seen.interrupted == Some(Interrupt::Crashed);
        if !result.as_ref().is_ok_and(crashed) {
            self.end_load();
        }
        result.map(|mut seen| {
            seen.window.busy_minutes = spent.busy_minutes;
            seen.window.core_busy_minutes = spent
                .core_minutes
                .into_iter()
                .map(|(core, minutes)| aituner_ai::CoreBusy { core, minutes })
                .collect();
            seen
        })
    }

    /// One run on the candidate; `reached` is raised to the clock it got to.
    /// Returns its speed; `None` means the trial does not go on, and what the
    /// run showed has been dealt with.
    pub(super) async fn run_pattern(
        &mut self,
        on: Attempt<'_>,
        run: &BenchRun,
        token: &CancelToken,
        reached: &mut Option<i32>,
        waiting_for_use: bool,
    ) -> Result<Option<f64>, MachineCrashed> {
        let seen = self
            .run_on_candidate(on, run, token, waiting_for_use)
            .await?;
        let Some(window) = seen else {
            return Ok(None);
        };
        *reached = (*reached).max(reached_mhz(&window, &self.cores));
        Ok(Some(window.iterations_per_s))
    }

    /// [`Executor::run_pattern`], returning what the run showed; `None` where
    /// the trial does not go on.
    pub(super) async fn run_on_candidate(
        &mut self,
        on: Attempt<'_>,
        run: &BenchRun,
        token: &CancelToken,
        waiting_for_use: bool,
    ) -> Result<Option<WindowSummary>, MachineCrashed> {
        // The bench reads the log during the run, so after this.
        let began = self.clock.now_unix_ms();
        let co_cores = co_cores_of(&on.trial.changes);
        let result = self
            .watched_run(run, LoadOf::Trial, token, &co_cores, waiting_for_use)
            .await;

        let interrupted = result.as_ref().ok().and_then(|seen| seen.interrupted);
        // Nothing is written: the daemon sees the crash at the next boot,
        // and the trial is still in the session then.
        if interrupted == Some(Interrupt::Crashed) {
            return Err(MachineCrashed);
        }
        // An error seen during the run counts whatever cut the run short.
        if let Ok(seen) = &result
            && (seen.mismatches > 0 || !seen.kernel_errors.is_empty())
        {
            self.condemn(on.trial, on.knobs, seen, began);
            return Ok(None);
        }
        if interrupted == Some(Interrupt::UserReturned) {
            if self.is_idle_test() {
                self.defer_after_return(on).await;
            } else {
                self.interrupt_trial(on).await;
            }
            return Ok(None);
        }
        // The command takes the candidate back.
        if self.inbox.stop_requested() {
            self.give_way(on).await;
            return Ok(None);
        }
        match result {
            Ok(seen) => {
                let window = seen.window.clone();
                Ok(self.judge(on, seen).await.then_some(window))
            }
            // Says nothing about the values.
            Err(e) => {
                eprintln!("brain: test run failed: {e}");
                if self.clear_of_errors(on).await {
                    self.break_trial(ConsultReason::ErrorEvent, NotRunReason::LoadFailed);
                }
                Ok(None)
            }
        }
    }

    /// Puts the changes on the hardware.
    async fn apply(
        &mut self,
        trial: &mut PendingTrial,
        expected: &[KnobState],
        logged: Option<u64>,
    ) -> Result<(), NotApplied> {
        let candidate_id = match self.hwd.reserve_candidate().await {
            Ok(id) => id,
            Err(error) => return Err(NotApplied::Blocked(self.hwd_blocked(&error))),
        };
        trial.candidate_id = Some(candidate_id.clone());
        trial.attempt = logged.map(|after| LimitAttempt {
            after,
            candidate_id: Some(candidate_id.clone()),
            kept: trial.limit_kept.clone(),
            factory: trial.limit_factory.clone(),
        });
        // The daemon may apply even if the reply never reaches us.
        if let Some(session) = &mut self.session {
            session.trial = Some(PendingTrial {
                apply_unconfirmed: true,
                ..trial.clone()
            });
        }
        if !self.save() {
            // No apply was sent. Keep the proposed trial to try once storage
            // is available, and cancel the unused reservation.
            self.retire_unsent();
            return Err(NotApplied::Blocked(self.bench_blocked()));
        }
        if self.inbox.is_pending() {
            self.retire_unsent();
            return Err(NotApplied::Settled);
        }
        let from_ms = self.clock.now_unix_ms();
        let applied = self
            .hwd
            .apply_reserved_candidate(candidate_id, trial.changes.clone(), expected.to_vec())
            .await;
        let refused = |e: &ApiError| {
            !matches!(
                e,
                ApiError::Hardware { .. } | ApiError::ReadbackMismatch { .. }
            )
        };
        if self.real_hardware
            && !matches!(&applied, Err(HwdError::Api(e)) if refused(e))
            && let Some(session) = &mut self.session
        {
            session.note_co_tried(&trial.changes, trial.applied_boot.as_deref(), from_ms);
        }
        let error = match applied {
            Ok(()) => {
                // What kept its values off the hardware is over.
                trial.not_run.why = None;
                trial.not_run.held = false;
                if !trial.limit_trial {
                    trial.broken_attempts = 0;
                }
                if let Some(session) = &mut self.session {
                    // Its first go is what an answer led to. Going on after
                    // the user was back is no progress: questions are asked
                    // beside it, and their refusals are counted on.
                    if !trial.was_cut() {
                        session.rejected_only_consults = 0;
                    }
                    session.trial = Some(trial.clone());
                }
                return if self.save() {
                    Ok(())
                } else {
                    self.break_trial(ConsultReason::ErrorEvent, NotRunReason::NotSaved);
                    self.revert_trial_candidate().await;
                    Err(NotApplied::Blocked(self.bench_blocked()))
                };
            }
            Err(error) => error,
        };
        eprintln!("brain: the candidate was not applied: {error}");
        // Only a limit trial of the slot has a mark to look from.
        let write_failed = match (&error, logged) {
            (HwdError::Api(ApiError::Hardware { wrote, .. }), Some(mark)) => match wrote {
                Some(wrote) => *wrote,
                None => self.took_back_a_write(mark).await,
            },
            _ => false,
        };
        // Move the reservation into cleanup even if the daemon rejected the
        // request: an ambiguous reply cannot prove that the write did not run.
        self.retire_attempt();
        // A daemon that answered has not left the candidate on.
        if matches!(error, HwdError::Api(_))
            && let Some(session) = &mut self.session
        {
            session.end_attempts();
        }
        if matches!(error, HwdError::Unavailable(_)) {
            self.count_unanswered();
        }
        if let Some(blocked) = self.unusable_daemon(&error) {
            return Err(blocked);
        }
        Err(match error {
            HwdError::Api(ApiError::KnobRejected { knob, rejection }) => {
                self.refuse_by_daemon(trial, &knob, rejection);
                NotApplied::Settled
            }
            HwdError::Api(ApiError::Stopped) => {
                if !self.return_to_slot()
                    && let Some(session) = &mut self.session
                {
                    session.take_trial();
                }
                if let Some(session) = &mut self.session {
                    session.user_stopped = true;
                    session.factory_reset_seen = true;
                }
                NotApplied::Settled
            }
            HwdError::Api(ApiError::ReadbackMismatch { knob, .. })
                if self.running_limit_trial() =>
            {
                self.end_unwritten(Some(&knob));
                NotApplied::Settled
            }
            HwdError::Api(ApiError::Hardware { .. }) if write_failed => {
                self.end_unwritten(None);
                NotApplied::Settled
            }
            _ => {
                self.break_trial(ConsultReason::ErrorEvent, NotRunReason::Refused);
                NotApplied::Settled
            }
        })
    }

    /// The daemon gave an identity for the attempt and then no answer to the
    /// apply. That may pass; an answer that is lost each time would have the
    /// attempt repeated without end, so it counts as one that could not be
    /// carried out.
    fn count_unanswered(&mut self) {
        if !self.real_hardware {
            return;
        }
        if !self.running_limit_trial() {
            let Some(trial) = self.session.as_mut().and_then(|s| s.trial.as_mut()) else {
                return;
            };
            trial.broken_attempts = trial.broken_attempts.saturating_add(1);
            if trial.broken_attempts < MAX_BROKEN_TRIALS {
                return;
            }
        }
        self.break_trial(ConsultReason::ErrorEvent, NotRunReason::NoAnswer);
    }

    /// What to wait for where `error` says that the daemon takes no candidate
    /// now, whatever its values. The status may not show it, so the next try
    /// must not follow at once. The trial is kept and nobody is asked, the
    /// model having nothing to learn from it; whether the candidate reached
    /// the hardware is the cleanup's to find out.
    pub(super) fn unusable_daemon(&self, error: &HwdError) -> Option<NotApplied> {
        let reason = match error {
            HwdError::Api(ApiError::Sleeping) => return Some(NotApplied::Sleeping),
            HwdError::Api(ApiError::MonitorOnly) => WaitReason::HwdMonitorOnly,
            HwdError::Api(ApiError::GuardTripped) => WaitReason::HwdGuardTripped,
            HwdError::Api(ApiError::StateChanged | ApiError::Malformed { .. }) => {
                WaitReason::HwdUnavailable
            }
            HwdError::Unavailable(_) => {
                return Some(NotApplied::Blocked(self.hwd_blocked(error)));
            }
            _ => return None,
        };
        Some(NotApplied::Blocked(Blocked {
            reason,
            hold: Hold::For(self.cfg.hwd_retry),
        }))
    }

    /// Waits for what keeps the changes from the hardware.
    pub(super) async fn wait_to_apply(&mut self, not_applied: NotApplied) {
        match not_applied {
            NotApplied::Settled => {}
            NotApplied::Sleeping => self.sleep(self.cfg.sleeping_retry).await,
            NotApplied::Blocked(blocked) => self.wait(blocked).await,
        }
    }

    /// [`Executor::retire_attempt`] for one whose apply was never sent: its
    /// values were at no time on the hardware.
    fn retire_unsent(&mut self) {
        if let Some(trial) = self.session.as_mut().and_then(|s| s.trial.as_mut()) {
            trial.applied_ms = None;
        }
        self.retire_attempt();
        if let Some(session) = &mut self.session {
            session.end_attempts();
        }
    }

    /// Cancels the current attempt while retaining its proposal for retry.
    pub(super) fn retire_attempt(&mut self) {
        if let Some(session) = &mut self.session
            && let Some(mut pending) = session.take_trial()
        {
            pending.candidate_id = None;
            pending.end_attempt(session.last_check_ms);
            pending.apply_unconfirmed = false;
            session.trial = Some(pending);
        }
    }

    /// The daemon refused a value of the trial.
    pub(super) fn refuse_by_daemon(
        &mut self,
        trial: &PendingTrial,
        knob: &KnobId,
        rejection: Rejection,
    ) {
        // The daemon stops at the first value it refuses; the others were
        // not judged.
        let judged: Vec<_> = trial
            .changes
            .iter()
            .filter(|change| &change.knob == knob)
            .cloned()
            .collect();
        self.record_trials(&judged, TrialOutcome::Rejected);
        let refused = judged
            .iter()
            .map(|change| {
                let rejection = rejection.clone();
                refusal(change, RejectReason::Limit { rejection })
            })
            .collect();
        self.refuse_trial(refused);
    }

    /// What `trials` say of the limits while a trial of the slot runs, which
    /// was decided with the slowdown `asked`; `None` where that decides
    /// nothing.
    pub(super) fn known_limits<'a>(
        &'a self,
        trials: &'a [TrialRecord],
        asked: Option<u32>,
    ) -> Option<Known<'a>> {
        let session = self.session.as_ref()?;
        (self.real_hardware && !session.limit_trials_stopped).then_some(Known {
            trials,
            goal: session.goal,
            asked,
            waiting: &[],
            allowed: &[],
            done: &session.done_knobs,
        })
    }

    /// Drops the trial and tells the model why at the next consultation.
    fn refuse_trial(&mut self, refused: Vec<Rejected>) {
        let only_braked = !refused.is_empty()
            && refused.iter().all(|r| {
                matches!(
                    r,
                    Rejected::Action { reason, .. } | Rejected::MarkDone { reason, .. }
                        if is_brake_reason(reason)
                )
            });
        if let Some(session) = &mut self.session {
            session.take_trial();
            session.pending_rejections.extend(refused);
            if !only_braked {
                count_rejected(session);
            }
        }
    }

    /// Gives up the pending trial because the model that is asked has failed
    /// its exam: nothing is applied, and a candidate left on the hardware is
    /// taken off. Whoever asks next is told it did not happen.
    pub(super) async fn drop_trial_of_failed_model(&mut self) {
        let trial = self.session.as_ref().and_then(|s| s.trial.clone());
        if self.real_hardware
            && let Some(trial) = trial
        {
            self.tell_untried(&trial, NotRunReason::ExamFailed, true);
            self.end_trial(ConsultReason::ErrorEvent);
            self.revert_trial_candidate().await;
            return;
        }
        let applied = self
            .session
            .as_ref()
            .and_then(|s| s.trial.as_ref())
            .filter(|t| t.applied_ms.is_some())
            .map(|t| t.changes.clone());
        if let Some(changes) = applied {
            self.record_trials(&changes, TrialOutcome::Interrupted);
            let id = self
                .session
                .as_ref()
                .and_then(|s| s.trial.as_ref()?.candidate_id.clone());
            self.note_verdict(id.as_deref());
        }
        self.end_trial(ConsultReason::ErrorEvent);
        self.revert_trial_candidate().await;
    }

    pub(super) fn end_trial(&mut self, reason: ConsultReason) {
        if let Some(session) = &mut self.session {
            session.take_trial();
            add_reason(&mut session.pending_reasons, reason);
        }
    }

    /// Ends a trial from which nothing was learnt, and that nothing outside
    /// cut short: no reason is given to ask the model at once. The model
    /// reads what became of it in the history at its next consultation, which
    /// waits as long as the pace says, the one that made the trial having led
    /// to nothing.
    pub(super) fn leave_untried(&mut self) {
        if let Some(session) = &mut self.session {
            session.take_trial();
        }
    }

    /// Ends a trial that could not be carried out. What keeps one from
    /// running may keep the next one too, so after a few in a row the model
    /// is no longer asked at once.
    /// A limit trial is kept, and counts its own attempts; `why` is what the
    /// model is told of it.
    pub(super) fn break_trial(&mut self, reason: ConsultReason, why: NotRunReason) {
        self.break_with(reason, why, true);
    }

    /// [`Executor::break_trial`] of a trial whose values are in the history
    /// already.
    pub(super) fn break_recorded(&mut self, reason: ConsultReason, why: NotRunReason) {
        self.break_with(reason, why, false);
    }

    fn break_with(&mut self, reason: ConsultReason, why: NotRunReason, record: bool) {
        if self.running_limit_trial() {
            let mut for_good = false;
            if let Some(session) = &mut self.session
                && let Some(trial) = &mut session.trial
            {
                trial.broken_attempts = trial.broken_attempts.saturating_add(1);
                for_good = trial.broken_attempts >= MAX_BROKEN_TRIALS
                    || session.limit_break_asks >= MAX_LIMIT_BREAK_ASKS;
                if !for_good {
                    session.limit_break_asks += 1;
                }
            }
            return self.break_limit_trial(reason, why, for_good);
        }
        if self.real_hardware {
            return self.end_untried(reason, why, record);
        }
        self.broken_trials = self.broken_trials.saturating_add(1);
        if self.broken_trials < MAX_BROKEN_TRIALS {
            self.end_trial(reason);
        } else if let Some(session) = &mut self.session {
            session.take_trial();
        }
    }

    /// The user came back: the trial is begun again later, a few times. One
    /// that keeps its finished runs goes on with those that are left, however
    /// often it is cut.
    pub(super) async fn interrupt_trial(&mut self, on: Attempt<'_>) {
        if !self.clear_of_errors(on).await {
            return;
        }
        let tripped = self.tripped_meanwhile(on).await;
        if tripped == Some(true) {
            return;
        }
        self.record_trials(&on.trial.changes, TrialOutcome::Interrupted);
        self.note_verdict(on.trial.candidate_id.as_deref());
        let keeps = self.keeps_progress(on.trial);
        let Some(pending) = self.session.as_mut().and_then(|s| s.trial.as_mut()) else {
            return;
        };
        if keeps {
            if !self.return_to_slot() {
                self.retire_attempt();
            }
            self.note_return(on.needs);
        } else {
            pending.interruptions = pending.interruptions.saturating_add(1);
            let too_often = pending.interruptions >= MAX_INTERRUPTIONS;
            if too_often && tripped.is_some() {
                self.end_trial(ConsultReason::Interrupted);
            } else {
                self.retire_attempt();
            }
        }
        self.revert_trial_candidate().await;
        if keeps && !on.trial.limit_trial {
            // Keeps a broken activity source from spinning. The slot has a
            // wait of its own.
            self.sleep(self.cfg.hwd_retry).await;
        }
    }
}

fn refusal(change: &KnobChange, reason: RejectReason) -> Rejected {
    Rejected::Action {
        knob: change.knob.clone(),
        value: change.value,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use aituner_schema::{Direction, KnobSpec, Unit};

    use super::*;

    /// A boost limit of factory 5550 that was lowered to 4000 and kept.
    fn lowered() -> KnobState {
        KnobState {
            spec: KnobSpec {
                id: "cpu.boost_limit_mhz".parse().unwrap(),
                unit: Unit::Mhz,
                step: 25,
                hw_min: 4000,
                hw_max: 6500,
                safe_min: 4000,
                safe_max: 6500,
                max_delta_per_change: 25,
                stable_direction: Direction::Decrease,
                min_margin_steps: 1,
                above_factory_requires_highest_performance: true,
                never_above_factory: false,
                factory_on_overheat: false,
                label: None,
                readback: true,
            },
            factory: 5550,
            current: 4000,
            lkg: 4000,
            effective_min: 4000,
            effective_max: 5550,
        }
    }

    #[test]
    fn a_limit_lowered_after_the_decision_is_not_raised_again() {
        let decided_at = |id: &str, base: i32| PendingTrial {
            changes: Vec::new(),
            done_after: Vec::new(),
            base: [(id.parse().unwrap(), base)].into(),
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
        };
        let kept = |id: &str, lkg: i32| {
            let mut state = lowered();
            state.spec.id = id.parse().unwrap();
            state.lkg = lkg;
            state.current = lkg;
            state
        };
        for id in [
            "cpu.ppt_w",
            "cpu.tdc_a",
            "cpu.edc_a",
            "cpu.temp_limit_c",
            "cpu.boost_limit_mhz",
        ] {
            let trial = decided_at(id, 120);
            let state = kept(id, 90);
            assert!(lowered_since_decided(&trial, &state, 100), "{id}");
            assert!(lowered_since_decided(&trial, &state, 120), "{id}");
            // Lowering further, or holding what the user set, goes on.
            assert!(!lowered_since_decided(&trial, &state, 90), "{id}");
            assert!(!lowered_since_decided(&trial, &state, 70), "{id}");
            // Nothing was lowered.
            assert!(!lowered_since_decided(&trial, &kept(id, 120), 140), "{id}");
            assert!(!lowered_since_decided(&trial, &kept(id, 130), 140), "{id}");
        }
        for id in ["cpu.co.core0", "gpu.power_limit_w"] {
            assert!(
                !lowered_since_decided(&decided_at(id, 120), &kept(id, 90), 100),
                "{id}"
            );
        }
    }

    #[test]
    fn real_hardware_takes_a_lowered_boost_back_to_factory() {
        for mode in [TestMode::NormalUse, TestMode::IdleOnly] {
            let mut session = Session::new(Goal::CoolQuiet, mode);
            session.boost_plateau = true;
            for value in [5000, 5550] {
                let refusal = real_boost_refusal(&session, &lowered(), value, false);
                assert_eq!(refusal, None, "{mode:?} {value}");
            }
            assert_eq!(
                real_boost_refusal(&session, &lowered(), 5575, false),
                Some(RejectReason::RealHardwareAutomaticBoostIncrease),
                "{mode:?}"
            );
        }
    }
}
