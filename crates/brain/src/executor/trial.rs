//! One trial of a candidate setting: putting it on the hardware and running
//! the tests of its phase on it.

use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{ConsultReason, RejectReason, Rejected, TrialOutcome, core_count};
use aituner_platform::PhysicalCore;
use aituner_schema::limits::check_margin;
use aituner_schema::{
    ApiError, CoreSelector, KnobChange, KnobId, KnobState, PatternKind, PhaseTest, Rejection,
    Sampling, Stage, TestMode, WaitReason,
};
use tokio::time::MissedTickBehavior;

use super::consult::count_rejected;
use super::model::{Blocked, Hold};
use super::reconcile::Reconciled;
use super::{Executor, MachineCrashed, add_reason};
use crate::bench::{BenchRun, CancelToken, Interrupt};
use crate::hwd_client::{HwdClient, HwdError};
use crate::idle_gate::IdleHold;
use crate::store::PendingTrial;

/// How often a trial is begun again after the user came back.
const MAX_INTERRUPTIONS: u32 = 3;
/// Trials in a row that could not be carried out before the next
/// consultation waits for its time.
const MAX_BROKEN_TRIALS: u32 = 3;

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
/// Core `n` is the one of the `n`th curve-optimizer knob and `cores[n]`,
/// which holds for the simulated hardware. A core that is not there is left
/// out, so the result may be empty.
pub fn expand(
    test: &PhaseTest,
    phase_id: &str,
    sampling: &Sampling,
    knob_cores: u32,
    cores: &[PhysicalCore],
    load: bool,
) -> Vec<BenchRun> {
    let cpu_of = |n: u32| {
        let core = usize::try_from(n).ok().and_then(|n| cores.get(n));
        let cpu = core.and_then(|core| core.logical_cpus.first().copied());
        if cpu.is_none() {
            eprintln!("brain: phase {phase_id:?}: there is no core {n} to test");
        }
        cpu
    };
    let mut runs = Vec::new();
    for pattern in &test.patterns {
        let cpus: Vec<Option<u32>> = match (pattern.kind, pattern.core) {
            (PatternKind::CpuAllCoreHeavy | PatternKind::Idle, _) => vec![None],
            (_, CoreSelector::All | CoreSelector::Each) => {
                (0..knob_cores).filter_map(cpu_of).map(Some).collect()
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

/// Why the changes are not on the hardware, as far as there is something
/// left to wait for.
enum NotApplied {
    /// The answer of the daemon has been dealt with.
    Settled,
    /// The computer is on its way to sleep.
    Sleeping,
    Blocked(Blocked),
}

impl Executor {
    /// The runs of the current phase. While monitoring they are those of the
    /// last phase with one of `changes`' knobs.
    pub(super) fn phase_runs(&self, changes: &[KnobChange], knobs: &[KnobState]) -> Vec<BenchRun> {
        let Some(session) = &self.session else {
            return Vec::new();
        };
        let Some(plan) = &session.plan else {
            return Vec::new();
        };
        let phase = plan.phases.get(session.phase_index).or_else(|| {
            let touches = |of: &[KnobId]| changes.iter().any(|c| of.contains(&c.knob));
            let found = plan.phases.iter().rev().find(|p| touches(&p.knobs));
            found.or(plan.phases.last())
        });
        let Some(phase) = phase else {
            return Vec::new();
        };
        expand(
            &phase.test,
            &phase.id,
            &phase.sampling,
            core_count(knobs),
            &self.cores,
            // A synthetic load only while the user is away.
            session.test_mode == TestMode::IdleOnly,
        )
    }

    /// Tries the pending changes: every run of the phase on them, then they
    /// are kept.
    pub(super) async fn run_trial(&mut self) -> Result<(), MachineCrashed> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        let Some(trial) = session.trial.clone() else {
            return Ok(());
        };
        let idle_only = session.test_mode == TestMode::IdleOnly;
        if idle_only && self.gate.is_none() {
            self.wait(Blocked::until_command(WaitReason::IdleUnsupported))
                .await;
            return Ok(());
        }
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return Ok(());
            }
        };
        // Also for a trial resumed after more failures became known.
        let failures = match self.store.failure_points() {
            Ok(failures) => failures,
            Err(e) => {
                eprintln!("brain: {e}");
                self.wait(self.bench_blocked()).await;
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
                        let rejection = check_margin(&state.spec, change.value, failed_at).err()?;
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
        let runs = self.phase_runs(&trial.changes, &knobs);
        if runs.is_empty() {
            // Nothing would be tested, so nothing may pass.
            eprintln!("brain: the plan has no test to run");
            self.break_trial(ConsultReason::ErrorEvent);
            return Ok(());
        }
        // Held until the candidate is kept or taken back.
        let hold = if idle_only {
            let Some(hold) = self.wait_for_idle("testing a candidate").await else {
                return Ok(());
            };
            // The wait can take long: what happened meanwhile comes first.
            match self.reconcile().await {
                Reconciled::Ready => {}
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
            if hold.cancel_token().reason().is_some() {
                drop(hold);
                // Also keeps a broken activity source from spinning.
                self.sleep(self.cfg.hwd_retry).await;
                return Ok(());
            }
            Some(hold)
        } else {
            None
        };
        if self.inbox.is_pending() {
            return Ok(());
        }
        self.publish(Stage::Testing, None);
        if let Err(not_applied) = self.apply(&trial).await {
            drop(hold);
            match not_applied {
                NotApplied::Settled => {}
                NotApplied::Sleeping => self.sleep(self.cfg.sleeping_retry).await,
                NotApplied::Blocked(blocked) => self.wait(blocked).await,
            }
            return Ok(());
        }

        let token = hold
            .as_ref()
            .map(IdleHold::cancel_token)
            .unwrap_or_default();
        for run in &runs {
            // The user may have come back between two runs.
            if token.reason() == Some(Interrupt::UserReturned) {
                self.interrupt_trial(&trial).await;
                return Ok(());
            }
            // A command comes first; a stop takes the candidate back itself.
            if self.inbox.is_pending() {
                if !self.inbox.stop_requested() {
                    self.revert_candidate().await;
                }
                return Ok(());
            }
            if !self.run_pattern(&trial, &knobs, run, &token).await? {
                return Ok(());
            }
        }
        self.keep(trial).await;
        Ok(())
    }

    /// One run on the candidate. `false` means the trial does not go on, and
    /// what the run showed has been dealt with.
    async fn run_pattern(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        run: &BenchRun,
        token: &CancelToken,
    ) -> Result<bool, MachineCrashed> {
        let watched = {
            let watcher = watch_revert(self.hwd.clone(), run.sampling, token.clone());
            let bench = &mut self.bench;
            let cancel = token.clone();
            async move {
                let mut running = bench.run(run, cancel);
                tokio::select! {
                    done = &mut running => done,
                    () = watcher => running.await,
                }
            }
        };
        let result = self.inbox.during_run(token, watched).await;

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
            self.condemn(trial, knobs, seen).await;
            return Ok(false);
        }
        if interrupted == Some(Interrupt::UserReturned) {
            self.interrupt_trial(trial).await;
            return Ok(false);
        }
        // The command takes the candidate back.
        if self.inbox.stop_requested() {
            return Ok(false);
        }
        match result {
            Ok(seen) => Ok(self.judge(trial, knobs, seen).await),
            // Says nothing about the values.
            Err(e) => {
                eprintln!("brain: test run failed: {e}");
                self.revert_candidate().await;
                self.break_trial(ConsultReason::ErrorEvent);
                Ok(false)
            }
        }
    }

    /// Puts the changes on the hardware.
    async fn apply(&mut self, trial: &PendingTrial) -> Result<(), NotApplied> {
        let applied = self.hwd.apply_candidate(trial.changes.clone()).await;
        let Err(error) = applied else {
            if let Some(session) = &mut self.session {
                session.rejected_only_consults = 0;
            }
            self.save();
            return Ok(());
        };
        eprintln!("brain: the candidate was not applied: {error}");
        // The status may not show it, so the next try must not follow at
        // once.
        let unusable = |reason| {
            NotApplied::Blocked(Blocked {
                reason,
                hold: Hold::For(self.cfg.hwd_retry),
            })
        };
        Err(match error {
            HwdError::Api(ApiError::KnobRejected { knob, rejection }) => {
                self.refuse_by_daemon(trial, &knob, rejection);
                NotApplied::Settled
            }
            HwdError::Api(ApiError::Stopped) => {
                if let Some(session) = &mut self.session {
                    session.user_stopped = true;
                    session.factory_reset_seen = true;
                    session.trial = None;
                }
                NotApplied::Settled
            }
            HwdError::Api(ApiError::Sleeping) => NotApplied::Sleeping,
            HwdError::Api(ApiError::MonitorOnly) => unusable(WaitReason::HwdMonitorOnly),
            HwdError::Api(ApiError::GuardTripped) => unusable(WaitReason::HwdGuardTripped),
            error @ HwdError::Unavailable(_) => {
                self.end_trial(ConsultReason::ErrorEvent);
                NotApplied::Blocked(self.hwd_blocked(&error))
            }
            HwdError::Api(_) | HwdError::Protocol(_) => {
                self.revert_candidate().await;
                self.break_trial(ConsultReason::ErrorEvent);
                NotApplied::Settled
            }
        })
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

    /// Drops the trial and tells the model why at the next consultation.
    fn refuse_trial(&mut self, refused: Vec<Rejected>) {
        if let Some(session) = &mut self.session {
            session.trial = None;
            session.pending_rejections.extend(refused);
            count_rejected(session);
        }
    }

    pub(super) fn end_trial(&mut self, reason: ConsultReason) {
        if let Some(session) = &mut self.session {
            session.trial = None;
            add_reason(&mut session.pending_reasons, reason);
        }
    }

    /// Ends a trial that could not be carried out. What keeps one from
    /// running may keep the next one too, so after a few in a row the model
    /// is no longer asked at once.
    pub(super) fn break_trial(&mut self, reason: ConsultReason) {
        self.broken_trials = self.broken_trials.saturating_add(1);
        if self.broken_trials < MAX_BROKEN_TRIALS {
            self.end_trial(reason);
        } else if let Some(session) = &mut self.session {
            session.trial = None;
        }
    }

    /// The user came back: the trial is begun again later, a few times.
    async fn interrupt_trial(&mut self, trial: &PendingTrial) {
        self.revert_candidate().await;
        self.record_trials(&trial.changes, TrialOutcome::Interrupted);
        let Some(pending) = self.session.as_mut().and_then(|s| s.trial.as_mut()) else {
            return;
        };
        pending.interruptions = pending.interruptions.saturating_add(1);
        if pending.interruptions >= MAX_INTERRUPTIONS {
            self.end_trial(ConsultReason::Interrupted);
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

/// Whether every value of `changes` is last-known-good in `knobs`.
pub(super) fn all_kept(changes: &[KnobChange], knobs: &[KnobState]) -> bool {
    changes.iter().all(|change| {
        knobs
            .iter()
            .any(|k| k.spec.id == change.knob && k.lkg == change.value)
    })
}
