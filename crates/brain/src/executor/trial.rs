//! One trial of a candidate setting: putting it on the hardware and running
//! the test on it.

use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{ConsultReason, RejectReason, Rejected, TrialOutcome};
use aituner_schema::limits::check_margin;
use aituner_schema::{
    ApiError, KnobChange, KnobId, KnobState, PatternKind, Rejection, Stage, TestMode, WaitReason,
};
use tokio::time::MissedTickBehavior;

use super::consult::count_rejected;
use super::model::Blocked;
use super::{Executor, MachineCrashed, add_reason};
use crate::bench::{BenchRun, CancelToken, Interrupt};
use crate::hwd_client::{HwdClient, HwdError};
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

impl Executor {
    /// The first pattern of the current phase as a run of the bench. While
    /// monitoring it is that of the last phase with one of `changes`' knobs.
    pub(super) fn phase_run(&self, changes: &[KnobChange]) -> Option<BenchRun> {
        let session = self.session.as_ref()?;
        let phases = &session.plan.as_ref()?.phases;
        let phase = phases.get(session.phase_index).or_else(|| {
            let touches = |knobs: &[_]| changes.iter().any(|c| knobs.contains(&c.knob));
            let found = phases.iter().rev().find(|p| touches(&p.knobs));
            found.or(phases.last())
        })?;
        let pattern = phase.test.patterns.first()?;
        let cpu = match pattern.kind {
            PatternKind::CpuSingleCoreLight
            | PatternKind::CpuSingleCoreHeavy
            | PatternKind::CpuTransitions => Some(*self.cores.first()?.logical_cpus.first()?),
            PatternKind::CpuAllCoreHeavy | PatternKind::Idle => None,
        };
        Some(BenchRun {
            phase_id: phase.id.clone(),
            kind: pattern.kind,
            cpu,
            period_ms: pattern.period_ms,
            duration: Duration::from_secs(u64::from(pattern.minutes) * 60),
            sampling: Duration::from_secs(phase.sampling.interval_s.max(1).into()),
            metrics: phase.sampling.metrics.clone(),
            // A synthetic load only while the user is away.
            load: session.test_mode == TestMode::IdleOnly,
        })
    }

    /// Tries the pending changes once.
    pub(super) async fn run_trial(&mut self) -> Result<(), MachineCrashed> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        let Some(trial) = session.trial.clone() else {
            return Ok(());
        };
        if session.test_mode == TestMode::IdleOnly && self.gate.is_none() {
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
        let Some(run) = self.phase_run(&trial.changes) else {
            eprintln!("brain: the plan has no test to run");
            self.break_trial();
            return Ok(());
        };
        if self.inbox.is_pending() {
            return Ok(());
        }
        self.publish(Stage::Testing, None);
        if !self.apply(&trial).await {
            return Ok(());
        }

        let token = CancelToken::new();
        let watched = {
            let watcher = watch_revert(self.hwd.clone(), run.sampling, token.clone());
            let bench = &mut self.bench;
            let cancel = token.clone();
            let run = &run;
            async move {
                let mut running = bench.run(run, cancel);
                tokio::select! {
                    done = &mut running => done,
                    () = watcher => running.await,
                }
            }
        };
        let result = self.inbox.during_run(&token, watched).await;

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
            self.condemn(&trial, &knobs, seen).await;
            return Ok(());
        }
        if interrupted == Some(Interrupt::UserReturned) {
            self.interrupt_trial(&trial).await;
            return Ok(());
        }
        // The command takes the candidate back.
        if self.inbox.stop_requested() {
            return Ok(());
        }
        match result {
            Ok(seen) => self.judge(trial, &knobs, seen).await,
            // Says nothing about the values.
            Err(e) => {
                eprintln!("brain: test run failed: {e}");
                self.revert_candidate().await;
                self.break_trial();
            }
        }
        Ok(())
    }

    /// Puts the changes on the hardware. `false` means they are not on it
    /// and the answer of the daemon has been dealt with.
    async fn apply(&mut self, trial: &PendingTrial) -> bool {
        let applied = self.hwd.apply_candidate(trial.changes.clone()).await;
        let Err(error) = applied else {
            if let Some(session) = &mut self.session {
                session.rejected_only_consults = 0;
            }
            self.save();
            return true;
        };
        eprintln!("brain: the candidate was not applied: {error}");
        match error {
            HwdError::Api(ApiError::KnobRejected { knob, rejection }) => {
                self.refuse_by_daemon(trial, &knob, rejection);
            }
            HwdError::Api(ApiError::Stopped) => {
                if let Some(session) = &mut self.session {
                    session.user_stopped = true;
                    session.factory_reset_seen = true;
                    session.trial = None;
                }
            }
            HwdError::Api(ApiError::Sleeping) => self.sleep(self.cfg.sleeping_retry).await,
            // The reconciliation waits for these to pass.
            HwdError::Api(ApiError::MonitorOnly | ApiError::GuardTripped) => {}
            error @ HwdError::Unavailable(_) => {
                self.end_trial(ConsultReason::ErrorEvent);
                self.wait(self.hwd_blocked(&error)).await;
            }
            HwdError::Api(_) | HwdError::Protocol(_) => {
                self.revert_candidate().await;
                self.break_trial();
            }
        }
        false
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
    pub(super) fn break_trial(&mut self) {
        self.broken_trials = self.broken_trials.saturating_add(1);
        if self.broken_trials < MAX_BROKEN_TRIALS {
            self.end_trial(ConsultReason::ErrorEvent);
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
