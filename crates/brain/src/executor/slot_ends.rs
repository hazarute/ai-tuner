//! What ends a limit trial, or a trial that waits beside it, from outside its
//! own runs: an old session, the daemon's log, a write that does not take, a
//! kept value and a decision about its knobs.

use aituner_ai::{RejectReason, Rejected, TrialOutcome, TrialRecord, is_boost_knob};
use aituner_schema::{Event, EventKind, KnobChange, KnobId, KnobState, RevertReason};

use super::consult::count_rejected;
use super::trial::{MAX_BROKEN_TRIALS, limits_before};
use super::{Executor, is_limit_trial};
use crate::store::{PendingTrial, Session};

/// Whether `trial` is a limit trial as far as `knobs` can tell: without the
/// boost knob a raise cannot be told from a lowering.
pub(super) fn is_unsorted_limit_trial(trial: &PendingTrial, knobs: &[KnobState]) -> bool {
    trial
        .changes
        .iter()
        .all(|c| !is_boost_knob(&c.knob) || knobs.iter().any(|k| k.spec.id == c.knob))
        && is_limit_trial(&trial.changes, knobs)
}

/// Whether `trial` changes `knob`.
fn names(trial: &PendingTrial, knob: &KnobId) -> bool {
    trial.changes.iter().any(|c| &c.knob == knob)
}

/// Whether `event` of the daemon says that the attempt of `trial` is over.
pub(super) fn ends_attempt(trial: &PendingTrial, event: &Event) -> bool {
    let over = matches!(
        event.kind,
        EventKind::CandidateReverted { .. }
            | EventKind::CandidatePromoted { .. }
            | EventKind::CandidateCrashed { .. }
    );
    over && trial
        .attempt
        .as_ref()
        .is_some_and(|a| a.may_have_logged(event))
}

impl Executor {
    /// A trial of a version that had no slot, or one that was not told as a
    /// limit trial when it was made, is never applied as it is: it goes to the
    /// slot, or where that is taken it is given up. `true` when the pending
    /// trial went either way.
    pub(super) fn sort_pending_limit_trial(&mut self, knobs: &[KnobState]) -> bool {
        let real = self.real_hardware;
        let Some(session) = &mut self.session else {
            return false;
        };
        let taken = session.load_trial.is_some();
        let Some(trial) = session.trial.as_mut() else {
            return false;
        };
        if !real || trial.limit_trial || !is_unsorted_limit_trial(trial, knobs) {
            return false;
        }
        if taken {
            let trial = session.take_trial();
            let carried = session.load_trial.as_ref().map(|t| t.changes.clone());
            if let (Some(trial), Some(carried)) = (trial, carried) {
                let told = self.give_up(&trial, &carried);
                if let Some(session) = &mut self.session {
                    session.pending_rejections.extend(told);
                }
            }
        } else {
            trial.limit_trial = true;
            trial.idle_test = false;
            trial.lacking_cores = None;
            trial.lacking_whole = None;
            self.return_to_slot();
        }
        true
    }

    /// Records as untested what `trial` would have tried and `carried` does
    /// not try with the same value, and returns what the model is to be told.
    /// The caller has taken the trial out of the session.
    pub(super) fn give_up(
        &mut self,
        trial: &PendingTrial,
        carried: &[KnobChange],
    ) -> Option<Rejected> {
        let lost: Vec<KnobChange> = trial
            .changes
            .iter()
            .filter(|c| !carried.contains(c))
            .cloned()
            .collect();
        if lost.is_empty() {
            return None;
        }
        self.record_trials(&lost, TrialOutcome::Untested);
        Some(Rejected::WaitingTrialDropped {
            knobs: lost.into_iter().map(|c| c.knob).collect(),
        })
    }

    /// Gives up the trials that wait beside the pending one, and a pending
    /// one that waits for a knob, about whose knobs a decision has decided:
    /// one of them is among `decided`, or a `revised` plan has no phase for
    /// it. `carried` are the values of the trial the decision makes.
    pub(super) fn drop_decided_trials(
        &mut self,
        decided: &[KnobId],
        revised: bool,
        carried: &[KnobChange],
    ) -> Vec<Rejected> {
        let Some(session) = &mut self.session else {
            return Vec::new();
        };
        let plan = session.plan.as_ref().filter(|_| revised);
        let is_decided = |trial: &PendingTrial| {
            decided.iter().any(|knob| names(trial, knob))
                || plan.is_some_and(|plan| {
                    trial
                        .changes
                        .iter()
                        .any(|c| !plan.phases.iter().any(|p| p.knobs.contains(&c.knob)))
                })
        };
        let (mut gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut session.held_trials)
            .into_iter()
            .partition(|t| is_decided(t));
        let pending = session.trial.as_ref().is_some_and(is_decided);
        session.held_trials = kept;
        if pending {
            gone.extend(session.take_trial());
        }
        gone.iter()
            .filter_map(|trial| self.give_up(trial, carried))
            .collect()
    }

    /// The limit trial whose attempt event `seq` came after, where the log has
    /// not shown that attempt to be over: the running one, or the one gone back
    /// to the slot.
    fn attempted_at(&self, seq: u64) -> Option<&PendingTrial> {
        let session = self.session.as_ref()?;
        let after = |t: &&PendingTrial| t.attempt.as_ref().is_some_and(|a| seq > a.after);
        let running = session.trial.as_ref().filter(after);
        running.or(session.load_trial.as_ref().filter(after))
    }

    /// Takes the limit trial of [`Executor::attempted_at`] out of the session.
    fn take_attempted(&mut self, seq: u64) -> Option<PendingTrial> {
        let its = self.attempted_at(seq)?.attempt.clone();
        let session = self.session.as_mut()?;
        match session.trial.as_ref().is_some_and(|t| t.attempt == its) {
            true => session.take_trial(),
            false => session.load_trial.take(),
        }
    }

    /// Takes the limit trial out of the session whose attempt `event` says the
    /// computer crashed under, with what was kept then. It may have gone back
    /// to the slot, with a verdict on the run that was cut: the daemon had not
    /// taken its values off yet.
    pub(super) fn take_crashed_attempt(
        &mut self,
        event: &Event,
        knobs: &[KnobState],
    ) -> Option<PendingTrial> {
        let crash = matches!(event.kind, EventKind::CandidateCrashed { .. });
        let attempt = self.attempted_at(event.seq)?.attempt.as_ref()?;
        if !crash || !attempt.may_have_logged(event) {
            return None;
        }
        let mut trial = self.take_attempted(event.seq)?;
        let attempt = trial.attempt.take()?;
        (trial.limit_kept, trial.limit_factory) = match attempt.factory.is_empty() {
            // Of a session of an earlier version.
            true => limits_before(&trial.changes, knobs),
            false => (attempt.kept, attempt.factory),
        };
        Some(trial)
    }

    /// A temperature limit tripped at event `seq`. A limit trial that was on
    /// the hardware then is over, wherever it is by now. `true` if one was.
    pub(super) fn end_tripped_limit_trial(&mut self, seq: u64) -> bool {
        let Some(trial) = self.take_attempted(seq) else {
            return false;
        };
        self.record_trials(&trial.changes, TrialOutcome::Thermal);
        self.note_limit_verdict(&trial);
        self.note_verdict(trial.candidate_id.as_deref());
        true
    }

    /// Notes that `event` of the daemon ends an attempt.
    pub(super) fn note_attempt_over(&mut self, event: &Event) {
        if let Some(session) = &mut self.session {
            let trials = session.attempted_trials();
            trials
                .filter(|t| ends_attempt(t, event))
                .for_each(|t| t.attempt = None);
        }
    }

    /// The knob of the attempted limit trial that `event` says could not be
    /// written. The same event is logged when a kept value cannot be put
    /// back, which says nothing of the trial.
    pub(super) fn unwritten_knob(&self, event: &Event) -> Option<KnobId> {
        let EventKind::ReadbackMismatch { knob, wrote, .. } = &event.kind else {
            return None;
        };
        let trial = self.attempted_at(event.seq)?;
        trial
            .changes
            .iter()
            .any(|c| &c.knob == knob && c.value == *wrote)
            .then(|| knob.clone())
    }

    /// Whether the model is still to be told that `value` of `knob` could not
    /// be written.
    pub(super) fn told_unwritten(&self, knob: &KnobId, value: i32) -> bool {
        self.session.as_ref().is_some_and(|s| {
            s.pending_rejections.iter().any(|r| {
                matches!(r, Rejected::Action { knob: k, value: v, reason: RejectReason::NotWritten }
                    if k == knob && *v == value)
            })
        })
    }

    /// Whether the daemon logged after event `mark` that it took a candidate
    /// back over a write, for a daemon whose answer does not say so. A hardware
    /// error without that is a refusal before anything was written; a log that
    /// cannot be read says nothing.
    pub(super) async fn took_back_a_write(&mut self, mark: u64) -> bool {
        match self.heard_since(mark).await {
            Ok(events) => events.iter().any(|e| {
                matches!(
                    e.kind,
                    EventKind::CandidateReverted {
                        reason: RevertReason::HardwareError | RevertReason::ReadbackMismatch
                    }
                )
            }),
            Err(e) => {
                eprintln!("brain: {e}");
                false
            }
        }
    }

    /// Ends the limit trial because the daemon could not write or verify the
    /// value of `knob`, or of one of them where that cannot be told. It is no
    /// failure of the values. A few in a row no longer ask at once.
    pub(super) fn end_unwritten(&mut self, knob: Option<&KnobId>) {
        let trial = if self.running_limit_trial() {
            self.session.as_mut().and_then(Session::take_trial)
        } else {
            self.session.as_mut().and_then(|s| s.load_trial.take())
        };
        let Some(trial) = trial else {
            return;
        };
        // The daemon writes the kept values with it, so the knob that failed
        // may be none of the trial's: then none of them was tried.
        let named = knob.filter(|knob| names(&trial, knob));
        let judged: Vec<KnobChange> = trial
            .changes
            .iter()
            .filter(|c| named.is_none_or(|knob| &c.knob == knob))
            .cloned()
            .collect();
        self.record_trials(&judged, TrialOutcome::Rejected);
        let untried = self.give_up(&trial, &judged);
        self.test_now = false;
        self.broken_trials = self.broken_trials.saturating_add(1);
        let ask = self.broken_trials < MAX_BROKEN_TRIALS;
        let Some(session) = &mut self.session else {
            return;
        };
        session
            .pending_rejections
            .extend(judged.into_iter().map(|c| Rejected::Action {
                knob: c.knob,
                value: c.value,
                reason: RejectReason::NotWritten,
            }));
        session.pending_rejections.extend(untried);
        if ask {
            count_rejected(session);
        }
    }

    /// Ends the running limit trial where its values are what is kept already
    /// and there is nothing to learn of them: the promote of an earlier attempt
    /// went through unseen, or somebody kept them by hand. No run of ours
    /// judged them, so it has not passed, and a re-test that is due stays due.
    /// `true` if it was ended.
    pub(super) fn end_if_kept(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        trials: &[TrialRecord],
    ) -> bool {
        let kept = |change: &KnobChange| {
            knobs
                .iter()
                .find(|k| k.spec.id == change.knob)
                .is_some_and(|k| k.lkg == change.value)
        };
        if !trial.changes.iter().all(kept) {
            return false;
        }
        // One of a value that was kept when it was decided is made to learn
        // what that value costs.
        let known = self.known_limits(trials, trial.max_slowdown_pct);
        let learns = known.is_some_and(|known| {
            trial.changes.iter().any(|c| {
                trial.base.get(&c.knob) == Some(&c.value) && known.may_try_kept(knobs, &c.knob)
            })
        });
        if learns {
            return false;
        }
        let Some(session) = &mut self.session else {
            return false;
        };
        session.take_trial();
        session
            .pending_rejections
            .extend(trial.changes.iter().map(|c| Rejected::Action {
                knob: c.knob.clone(),
                value: c.value,
                reason: RejectReason::AlreadyKept,
            }));
        count_rejected(session);
        self.test_now = false;
        true
    }

    /// Ends the pending trial that waits for a knob, over an error the model
    /// has yet to hear of: it is recorded as untested and the model told.
    /// `false` where no pending trial waits for one.
    pub(super) fn end_parked_by_error(&mut self) -> bool {
        if self.trial_missing.is_empty() {
            return false;
        }
        let trial = self.session.as_mut().and_then(Session::take_trial);
        let Some(trial) = trial else {
            return false;
        };
        self.trial_missing.clear();
        self.tell_given_up(&[trial]);
        true
    }

    /// Records trials that were taken out of the session as untested and has
    /// the model told of them.
    pub(super) fn tell_given_up(&mut self, gone: &[PendingTrial]) {
        let told: Vec<_> = gone
            .iter()
            .filter_map(|trial| self.give_up(trial, &[]))
            .collect();
        if let Some(session) = &mut self.session {
            session.pending_rejections.extend(told);
        }
    }

    /// An error the model has yet to hear of ends a trial that waits for a
    /// knob, as it ends any trial that is not on the hardware. A trial that
    /// was only set aside for another is kept.
    pub(super) fn end_parked_trials(&mut self, knobs: Option<&[KnobState]>) {
        self.end_parked_by_error();
        let real = self.real_hardware;
        let Some(session) = &mut self.session else {
            return;
        };
        let misses = |trial: &PendingTrial| {
            real && knobs.is_some_and(|knobs| {
                trial
                    .changes
                    .iter()
                    .any(|c| !knobs.iter().any(|k| k.spec.id == c.knob))
            })
        };
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut session.held_trials)
            .into_iter()
            .partition(|t| misses(t));
        session.held_trials = kept;
        self.tell_given_up(&gone);
    }
}
