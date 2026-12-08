//! What a finished test run says about the candidate.

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_platform::KernelErrorKind;
use aituner_schema::limits::moved_away;
use aituner_schema::{ApiError, Event, EventKind, KnobState, Rejection};

use super::consult::finish;
use super::trial::all_kept;
use super::{Executor, add_reason};
use crate::bench::{Interrupt, Observation};
use crate::hwd_client::HwdError;
use crate::store::PendingTrial;

impl Executor {
    /// Ends a trial whose run saw a wrong computation or a hardware error.
    pub(super) async fn condemn(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        seen: &Observation,
    ) {
        self.record_window(&seen.window);
        // A stop that is waiting must be stored before the daemon is asked.
        let stopping = self.inbox.stop_queued();
        let now = self.clock.now_unix_ms();
        if let Some(session) = &mut self.session {
            session.last_check_ms = now;
            session.user_stopped |= stopping;
        }
        self.fail_trial(trial, knobs, seen).await;
    }

    /// Judges a run that saw no error of its own. `true` if nothing else
    /// speaks against the candidate and no command waits.
    pub(super) async fn judge(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        seen: Observation,
    ) -> bool {
        self.record_window(&seen.window);
        let since = self.session.as_ref().and_then(|s| s.last_event_seq);
        // The status first: the events behind what it shows are logged then.
        let looked = match self.hwd.status().await {
            Ok(status) => {
                let events = self
                    .hwd
                    .events_since(since.unwrap_or(status.last_event_seq));
                events.await.map(|events| (status, events))
            }
            Err(e) => Err(e),
        };
        let (status, events) = match looked {
            Ok(looked) => looked,
            // The trial stays for the reconciliation to deal with.
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return false;
            }
        };
        if !self.note_events_of_trial(trial, &events) {
            return false;
        }

        if seen.interrupted == Some(Interrupt::HwdReverted) || !status.candidate_active {
            let thermal = events
                .iter()
                .any(|e| matches!(e.kind, EventKind::ThermalTrip { .. }));
            if thermal {
                self.record_trials(&trial.changes, TrialOutcome::Thermal);
                self.end_trial(ConsultReason::Thermal);
            } else {
                self.record_trials(&trial.changes, TrialOutcome::Interrupted);
                // A daemon that keeps taking the candidate back would have
                // the model asked about every trial.
                self.break_trial(ConsultReason::Interrupted);
            }
            return false;
        }
        let demanding = events.iter().any(|e| {
            e.kind.is_mandatory_consult() && !matches!(e.kind, EventKind::GoalChanged { .. })
        });
        if demanding {
            self.fail_trial(trial, knobs, &seen).await;
            false
        } else if self.inbox.is_pending() {
            // The command comes first; the trial is begun again after it.
            self.revert_candidate().await;
            false
        } else {
            true
        }
    }

    /// Notes what the daemon logged during the run. `false` means the trial
    /// is gone with it, as after a factory reset.
    fn note_events_of_trial(&mut self, trial: &PendingTrial, events: &[Event]) -> bool {
        // Out of the way, so that the events do not record it as well.
        if let Some(session) = &mut self.session {
            session.trial = None;
        }
        for event in events {
            self.take_event(event);
        }
        let now = self.clock.now_unix_ms();
        let crashed = events.iter().any(|e| {
            matches!(
                e.kind,
                EventKind::CandidateCrashed { .. } | EventKind::UncleanBootAtLkg { .. }
            )
        });
        let Some(session) = &mut self.session else {
            return false;
        };
        session.last_check_ms = now;
        let goes_on = !crashed && session.plan.is_some();
        if goes_on {
            session.trial = Some(trial.clone());
        }
        self.save();
        goes_on
    }

    /// Ends the trial as failed and marks a candidate still on the hardware.
    /// Only a value that moved away from stability can be blamed.
    async fn fail_trial(&mut self, trial: &PendingTrial, knobs: &[KnobState], seen: &Observation) {
        let kind = |wanted: fn(&KernelErrorKind) -> bool| {
            seen.kernel_errors.iter().any(|e| wanted(&e.kind))
        };
        let (outcome, note) = if seen.mismatches > 0 {
            (TrialOutcome::ComputeMismatch, "wrong computation")
        } else if kind(|k| matches!(k, KernelErrorKind::Mce)) {
            (TrialOutcome::Mce, "machine check")
        } else if kind(|k| matches!(k, KernelErrorKind::NvidiaXid { .. })) {
            (TrialOutcome::NvidiaXid, "GPU driver error")
        } else {
            (TrialOutcome::Interrupted, "hardware daemon event")
        };
        let (blamed, others): (Vec<_>, Vec<_>) =
            trial.changes.iter().cloned().partition(|change| {
                let Some(state) = knobs.iter().find(|k| k.spec.id == change.knob) else {
                    return false;
                };
                let from = trial.base.get(&change.knob).unwrap_or(&state.lkg);
                moved_away(&state.spec, *from, change.value)
            });
        self.record_trials(&others, TrialOutcome::Interrupted);
        self.record_trials(&blamed, outcome);
        self.broken_trials = 0;
        self.end_trial(ConsultReason::ErrorEvent);
        self.save();
        // The daemon may have taken it back already.
        if let Ok(status) = self.hwd.status().await
            && !status.candidate_active
        {
            return;
        }
        // A candidate that stays is taken back by the reconciliation.
        if let Err(e) = self.hwd.mark_failed(note.into()).await {
            eprintln!("brain: cannot mark the candidate as failed: {e}");
        }
    }

    /// Makes the candidate that passed the last-known-good setting.
    pub(super) async fn keep(&mut self, trial: PendingTrial) {
        let error = match self.hwd.promote().await {
            Ok(()) => return self.pass(&trial),
            Err(error) => error,
        };
        eprintln!("brain: cannot keep the candidate: {error}");
        match error {
            HwdError::Api(ApiError::KnobRejected {
                knob,
                rejection: rejection @ Rejection::MarginTooSmall { .. },
            }) => {
                self.revert_candidate().await;
                self.refuse_by_daemon(&trial, &knob, rejection);
            }
            _ => {
                // No candidate and the values in place: the daemon did keep
                // them, only its answer was lost or incomplete.
                let gone = matches!(
                    self.hwd.revert().await,
                    Err(HwdError::Api(ApiError::NoCandidate))
                );
                if gone
                    && let Ok(knobs) = self.hwd.knobs().await
                    && all_kept(&trial.changes, &knobs)
                {
                    self.pass(&trial);
                } else {
                    self.break_trial(ConsultReason::ErrorEvent);
                }
            }
        }
    }

    fn pass(&mut self, trial: &PendingTrial) {
        self.record_trials(&trial.changes, TrialOutcome::Passed);
        self.broken_trials = 0;
        if let Some(session) = &mut self.session {
            for knob in &trial.done_after {
                finish(session, knob.clone());
            }
            session.trial = None;
            add_reason(&mut session.pending_reasons, ConsultReason::TrialPassed);
        }
    }
}
