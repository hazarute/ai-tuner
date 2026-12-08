//! Bringing the session in line with what the daemon says before any work.

use aituner_ai::{ConsultReason, EventBrief, TrialOutcome};
use aituner_schema::{ApiError, Event, EventKind, KnobChange, WaitReason};

use super::model::{Blocked, Hold};
use super::{Executor, add_reason};
use crate::hwd_client::HwdError;

pub(super) enum Reconciled {
    /// Work may go on.
    Ready,
    /// The daemon was put back to factory settings; tuning stops.
    Stopped,
    Blocked(Blocked),
}

impl Executor {
    pub(super) async fn reconcile(&mut self) -> Reconciled {
        let mut status = match self.hwd.status().await {
            Ok(status) => status,
            Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
        };
        let Some(goal) = self.session.as_ref().map(|s| s.goal) else {
            return Reconciled::Stopped;
        };
        // The daemon could not be told the goal at the start. Being stopped
        // then is left over from before, not a new factory reset.
        if self.goal_unsent {
            if status.goal != Some(goal) || status.stopped {
                if let Err(e) = self.hwd.set_goal(goal).await {
                    return Reconciled::Blocked(self.hwd_blocked(&e));
                }
                status = match self.hwd.status().await {
                    Ok(status) => status,
                    Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
                };
            }
            self.goal_unsent = false;
        }
        let Some(session) = &mut self.session else {
            return Reconciled::Stopped;
        };
        if status.stopped {
            session.user_stopped = true;
            session.factory_reset_seen = true;
            return Reconciled::Stopped;
        }
        let unusable = if status.monitor_only {
            Some(WaitReason::HwdMonitorOnly)
        } else if status.guard_tripped {
            Some(WaitReason::HwdGuardTripped)
        } else {
            None
        };
        if let Some(reason) = unusable {
            return Reconciled::Blocked(Blocked {
                reason,
                hold: Hold::For(self.cfg.hwd_retry),
            });
        }

        // A first session starts from now. A daemon that lost its event log
        // counts from the beginning again.
        let since = session
            .last_event_seq
            .map_or(status.last_event_seq, |seq| seq.min(status.last_event_seq));
        session.last_event_seq = Some(since);
        let events = match self.hwd.events_since(since).await {
            Ok(events) => events,
            Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
        };
        for event in &events {
            self.take_event(event);
        }
        // Before anything else is awaited: trials recorded for these events
        // must not be recorded again if the brain ends here.
        self.save();

        // A candidate nobody is testing: the brain ended in mid-trial.
        if status.candidate_active {
            let reverted = self.hwd.revert().await;
            self.drop_trial(TrialOutcome::Interrupted);
            self.save();
            match reverted {
                Ok(()) | Err(HwdError::Api(ApiError::NoCandidate)) => {}
                Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
            }
        }
        Reconciled::Ready
    }

    pub(super) fn hwd_blocked(&self, error: &HwdError) -> Blocked {
        eprintln!("brain: {error}");
        Blocked {
            reason: WaitReason::HwdUnavailable,
            hold: Hold::For(self.cfg.hwd_retry),
        }
    }

    /// Notes one event of the daemon. After one that demands a consultation
    /// no trial goes on without it.
    pub(super) fn take_event(&mut self, event: &Event) {
        if let Some(session) = &mut self.session {
            session.last_event_seq = Some(event.seq);
        }
        let reason = match &event.kind {
            EventKind::CandidateCrashed { values } => {
                // The only record of the trial that crashed.
                let changes: Vec<_> = values
                    .iter()
                    .map(|(knob, &value)| KnobChange {
                        knob: knob.clone(),
                        value,
                    })
                    .collect();
                self.record_trials(&changes, TrialOutcome::Crashed);
                self.forget_trial();
                Some(ConsultReason::Crash)
            }
            EventKind::UncleanBootAtLkg { .. } => {
                self.forget_trial();
                Some(ConsultReason::Crash)
            }
            // Also seen here when the daemon was not stopped any more by the
            // time it was looked at.
            EventKind::FactoryReset => {
                if let Some(session) = &mut self.session {
                    session.drop_plan();
                }
                None
            }
            // Our own doing.
            EventKind::GoalChanged { .. } => return,
            EventKind::ThermalTrip { .. } => {
                self.drop_trial(TrialOutcome::Thermal);
                Some(ConsultReason::Thermal)
            }
            kind if kind.is_mandatory_consult() => {
                self.drop_trial(TrialOutcome::Interrupted);
                Some(ConsultReason::ErrorEvent)
            }
            _ => None,
        };
        if let Some(session) = &mut self.session {
            if let Some(reason) = reason {
                add_reason(&mut session.pending_reasons, reason);
            }
            session.pending_events.push(EventBrief::from(&event.kind));
        }
    }

    fn forget_trial(&mut self) {
        if let Some(session) = &mut self.session {
            session.trial = None;
        }
    }

    /// Ends the pending trial, recording its values with `outcome`.
    fn drop_trial(&mut self, outcome: TrialOutcome) {
        if let Some(trial) = self.session.as_mut().and_then(|s| s.trial.take()) {
            self.record_trials(&trial.changes, outcome);
        }
    }
}
