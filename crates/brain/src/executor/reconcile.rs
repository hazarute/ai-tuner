//! Bringing the session in line with what the daemon says before any work.

use std::collections::BTreeMap;

use aituner_ai::{
    ConsultReason, EventBrief, NotRunReason, TrialOutcome, is_boost_knob, raises_boost,
};
use aituner_schema::limits::moved_away;
use aituner_schema::{
    ApiError, CoolingEmergency, Event, EventKind, KnobChange, KnobId, KnobState, RevertReason,
    Status, WaitReason,
};

use crate::store::{PendingTrial, SeenCo, co_core_of};

use super::deaths::{Ended, slow_fan_in};
use super::model::{Blocked, Hold};
use super::progress::casts_doubt;
use super::recheck::{note_kept_co, tuned_changes};
use super::{Executor, add_reason, is_ceiling, missing_plan_knobs};
use crate::hwd_client::HwdError;

/// Most events kept for the next consultation, the newest ones.
const MAX_PENDING_EVENTS: usize = 50;

pub(super) enum Reconciled {
    /// Work may go on.
    Ready {
        candidate_active: bool,
    },
    /// The daemon was put back to factory settings; tuning stops.
    Stopped,
    Blocked(Blocked),
}

/// Whether `event` says a CPU ceiling was kept, put back or set aside.
fn changes_ceiling(event: &EventKind) -> bool {
    match event {
        EventKind::LkgOutOfRange { knob, .. } => is_ceiling(knob),
        EventKind::LimitsSnappedToFactory { knobs }
        | EventKind::SavedValuesNotOffered { knobs } => knobs.iter().any(is_ceiling),
        EventKind::CandidatePromoted { values } => values.keys().any(is_ceiling),
        _ => false,
    }
}

/// Whether `event` says that the computer crashed.
pub(super) fn is_crash(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::CandidateCrashed { .. } | EventKind::UncleanBootAtLkg { .. }
    )
}

impl Executor {
    /// Whether the daemon's log was last taken up in the present boot, as far
    /// as both can be told: then the computer has not crashed since. The
    /// simulated one crashes without that of the brain.
    pub(super) fn heard_in_this_boot(&self) -> bool {
        let heard = self.session.as_ref().and_then(|s| s.heard_in.as_ref());
        self.real_hardware && heard.is_some() && heard == self.bench.boot_id().as_ref()
    }

    /// What the daemon logged after event `seq`, the last one taken up. This
    /// is the one place that tells a crash of the computer from the death of
    /// the daemon alone, which a daemon that cannot tell its boot, or one of
    /// the previous version, logs the same: that only ended what was on.
    pub(super) async fn heard_since(&mut self, seq: u64) -> Result<Vec<Event>, HwdError> {
        let mut events = self.hwd.events_since(seq).await?;
        if self.heard_in_this_boot() {
            for event in events.iter_mut().filter(|e| is_crash(e)) {
                let reason = RevertReason::Shutdown;
                event.kind = EventKind::CandidateReverted { reason };
                if !self.no_crash.contains(&event.seq) {
                    self.no_crash.push(event.seq);
                }
            }
        }
        Ok(events)
    }

    /// How the daemon ended while the candidate `id` was on and the computer
    /// went on, if it did: `events`, as they were heard last, say that it took
    /// the candidate back at an orderly end, unless they took a death for a
    /// crash or its `status` tells of a start that followed no shutdown.
    pub(super) fn daemon_ended_under(
        &self,
        id: Option<&str>,
        events: &[Event],
        status: &Status,
    ) -> Option<Ended> {
        if id.is_none() || !self.heard_in_this_boot() {
            return None;
        }
        let its = |e: &&Event| e.candidate_id.is_none() || e.candidate_id.as_deref() == id;
        let mut its = events.iter().filter(its);
        if self.daemon_was_killed(status) || its.clone().any(|e| self.no_crash.contains(&e.seq)) {
            return Some(Ended::Killed);
        }
        let reason = RevertReason::Shutdown;
        its.any(|e| e.kind == EventKind::CandidateReverted { reason })
            .then_some(Ended::Orderly)
    }

    pub(super) async fn reconcile(&mut self) -> Reconciled {
        // The reference is taken back wherever it was left, before anything
        // else is made of the state of the hardware.
        let reference = self.reference_is_open();
        if reference && let Err(blocked) = self.cleanup_candidate().await {
            return Reconciled::Blocked(blocked);
        }
        let mut status = match self.hwd.status().await {
            Ok(status) => status,
            Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
        };
        self.real_hardware = status.real_hardware;
        let Some(session) = &self.session else {
            return Reconciled::Stopped;
        };
        // Until then a test would run without them.
        if status.kept_values_pending {
            let retry = self.cfg.hwd_retry;
            return Reconciled::Blocked(Blocked::after(WaitReason::HwdUnavailable, retry));
        }
        let goal = session.goal;
        let lost_log = session
            .last_event_seq
            .is_some_and(|seq| seq > status.last_event_seq);
        // A first session starts from now. A daemon that lost its event log
        // counts from the beginning again.
        let since = session
            .last_event_seq
            .map_or(status.last_event_seq, |seq| seq.min(status.last_event_seq));
        let events = match self.heard_since(since).await {
            Ok(events) => events,
            Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
        };
        // After a crash the candidate was not on the hardware of this boot,
        // and the daemon's event says what there is to say.
        let rebooted = events.iter().any(is_crash);
        let candidate_id = self
            .session
            .as_ref()
            .and_then(|s| s.trial.as_ref()?.candidate_id.as_deref());
        let owned_trial = candidate_id.is_some();
        let ended = match status.candidate_active {
            true => None,
            false => self.daemon_ended_under(candidate_id, &events, &status),
        };
        let trial = self.session.as_ref().and_then(|s| s.trial.as_ref());
        let under_test = trial
            .filter(|t| t.candidate_id.is_some() || t.applied_ms.is_some())
            .map(|t| t.changes.clone());
        if !rebooted
            && (!status.candidate_active
                || (owned_trial && candidate_id == status.candidate_id.as_deref()))
            && let Err(blocked) = self.judge_unfinished().await
        {
            return Reconciled::Blocked(blocked);
        }
        if reference
            && !rebooted
            && let Err(blocked) = self
                .look_behind_reference(&events, status.last_event_seq)
                .await
        {
            return Reconciled::Blocked(blocked);
        }
        if let Err(blocked) = self.take_events(&events, true).await {
            return Reconciled::Blocked(blocked);
        }
        // The daemon of the previous version only logs it, and that may have
        // been heard in the step before.
        let killed = self.daemon_was_killed(&status) || !self.no_crash.is_empty();
        self.no_crash.clear();
        if rebooted {
            self.note_stopped_crash();
        }
        let deadly = self.take_deadly_load(rebooted, killed);
        self.carry_progress_over(&status, lost_log);
        let ended = match &deadly {
            Some(mark) if mark.of_trial() => Some(Ended::Killed),
            _ => ended,
        };
        if reference {
            self.end_reference(killed || ended == Some(Ended::Killed));
        }
        match deadly {
            Some(mark) if mark.retest => self.count_retest_death(&mark),
            Some(mark) if mark.baseline => self.count_baseline_death(),
            _ => {}
        }
        // With no candidate on the hardware every attempt is over, and the
        // status was read before the events.
        if !status.candidate_active
            && let Some(session) = &mut self.session
        {
            session.end_attempts();
        }
        if events.is_empty()
            && let Some(session) = &mut self.session
        {
            session.last_event_seq = Some(since);
        }
        // A test of the curve-optimizer values lasts within one step of the
        // executor, so one still marked here was cut short by the end of the
        // brain. The mark goes only after the events were taken up, so that
        // handling them can still see it.
        if let Some(session) = &mut self.session {
            session.clear_recheck_mark();
        }
        if owned_trial
            || (self.is_idle_test()
                && self
                    .session
                    .as_ref()
                    .and_then(|s| s.trial.as_ref())
                    .is_some_and(|t| t.applied_ms.is_some()))
        {
            if let Some(ended) = ended {
                self.repeat_after_end(ended, under_test.as_deref().unwrap_or_default());
            } else if self.is_idle_test() {
                self.defer_unfinished_idle_trial();
            } else {
                // It might have been applied or promoted before the response was
                // lost. Neither is a passing verdict for the unfinished trial.
                self.drop_cut_trial();
            }
        }
        // What the daemon had to say of the plan's trials is taken up now.
        if let Some(session) = &mut self.session
            && session.outdated_plan_of.is_some()
        {
            session.drop_plan();
        }
        let cleanup = self
            .session
            .as_ref()
            .is_some_and(|s| s.candidate_cleanup.is_some());
        // Save the event cursor, outcomes and cleanup intent together. An
        // already committed reservation still permits a plain rollback.
        if let Err(blocked) = self.cleanup_candidate().await {
            return Reconciled::Blocked(blocked);
        }
        // Saved with what it asks for: a crash is not heard of twice.
        self.log_heard = true;
        if cleanup {
            status = match self.hwd.status().await {
                Ok(status) => status,
                Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
            };
        }
        if let Some(session) = &mut self.session
            && session.goal_pending
        {
            // Without a baseline (old sessions or hwd unreachable at Start),
            // retry only when there is no evidence of a factory reset.
            let reset_id = &status.factory_reset_id;
            let start_is_current = session.goal_pending_reset.as_ref().map_or_else(
                || reset_id.is_empty() && !status.stopped,
                |expected| expected == reset_id,
            );
            if !start_is_current {
                session.drop_plan();
                session.user_stopped = true;
                session.factory_reset_seen = true;
                session.goal_pending = false;
                session.goal_pending_reset = None;
                return Reconciled::Stopped;
            }
            if status.goal != Some(goal) || status.stopped {
                if let Err(e) = self
                    .hwd
                    .set_goal_if_reset_unchanged(goal, reset_id.clone())
                    .await
                {
                    return Reconciled::Blocked(self.hwd_blocked(&e));
                }
                let updated = match self.hwd.status().await {
                    Ok(status) => status,
                    Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
                };
                if updated.factory_reset_id != *reset_id {
                    return Reconciled::Blocked(
                        self.hwd_blocked(&HwdError::Api(ApiError::StateChanged)),
                    );
                }
                status = updated;
            }
            if status.goal == Some(goal) && !status.stopped {
                if self.real_hardware
                    && let Some(plan) = session.plan.clone()
                {
                    let knobs = match self.hwd.knobs().await {
                        Ok(knobs) => knobs,
                        Err(e) => return Reconciled::Blocked(self.hwd_blocked(&e)),
                    };
                    if !missing_plan_knobs(&plan, &knobs).is_empty() {
                        session.drop_plan();
                    }
                }
                session.goal_pending = false;
                session.goal_pending_reset = None;
            }
        }
        if status.stopped {
            if let Some(session) = &mut self.session {
                session.user_stopped = true;
                session.factory_reset_seen = true;
                session.goal_pending = false;
                session.goal_pending_reset = None;
            }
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
        Reconciled::Ready {
            candidate_active: status.candidate_active,
        }
    }

    /// Reads the log for an attempt that nobody judged to its end, because
    /// the brain ended or the daemon could not be asked. This comes before
    /// the trial is dropped or taken up again.
    pub(super) async fn judge_unfinished(&mut self) -> Result<(), Blocked> {
        let Some(trial) = self.session.as_ref().and_then(|s| s.trial.clone()) else {
            return Ok(());
        };
        if trial.apply_unconfirmed {
            return Ok(());
        }
        let Some(applied_ms) = trial.applied_ms else {
            return Ok(());
        };
        // The log only has this boot's errors. After a restart they were
        // raised by what is kept, not by the candidate.
        let boot = self.bench.boot_id();
        if let (Some(then), Some(now)) = (&trial.applied_boot, &boot)
            && then != now
        {
            if !trial.idle_test {
                self.drop_cut_trial();
            }
            return Ok(());
        }
        let began = self.clock.now_unix_ms();
        match self.bench.errors_since(applied_ms).await {
            Ok(errors) if errors.is_empty() => {
                if let Some(session) = &mut self.session
                    && let Some(trial) = &mut session.trial
                {
                    trial.end_attempt(session.last_check_ms);
                }
            }
            Ok(errors) => {
                let knobs = self.hwd.knobs().await;
                let knobs = knobs.map_err(|e| self.hwd_blocked(&e))?;
                self.fail_trial(&trial, &knobs, 0, &[], &errors, began);
            }
            Err(e) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                self.void_progress();
            }
        }
        Ok(())
    }

    pub(super) fn hwd_blocked(&self, error: &HwdError) -> Blocked {
        eprintln!("brain: {error}");
        Blocked {
            reason: WaitReason::HwdUnavailable,
            hold: Hold::For(self.cfg.hwd_retry),
        }
    }

    /// Notes events of the daemon, in order. The trial of the session, which
    /// the events may end, is what a crash is blamed against. When
    /// `blame_recheck` is true (reconciliation), an `UncleanBootAtLkg` blames
    /// what is kept, or the values stored for a re-test that was running.
    pub(super) async fn take_events(
        &mut self,
        events: &[Event],
        blame_recheck: bool,
    ) -> Result<(), Blocked> {
        let trial = self.session.as_ref().and_then(|s| s.trial.clone());
        let knobs = self.knobs_for_events(events, blame_recheck).await?;
        // Whether the pending trial waits for a knob decides what an error
        // among the events does to it; after a restart nothing says so yet.
        if !knobs.is_empty() {
            self.note_parked_trial(Some(&knobs));
        }
        for event in events {
            self.take_event(event, &knobs, trial.as_ref(), blame_recheck);
        }
        self.note_seen(&knobs);
        Ok(())
    }

    /// The knobs, when `events` cannot be taken up without them: a crash of a
    /// candidate has to be blamed on values, an unclean boot on real hardware
    /// on what is kept, and a kept boost value is a raise only above factory.
    async fn knobs_for_events(
        &mut self,
        events: &[Event],
        blame_recheck: bool,
    ) -> Result<Vec<KnobState>, Blocked> {
        let unclean_needs_knobs = blame_recheck
            && self.real_hardware
            && events
                .iter()
                .any(|e| matches!(e.kind, EventKind::UncleanBootAtLkg { .. }));
        let parked_may_end = self.real_hardware
            && self.session.as_ref().is_some_and(|s| {
                s.trial
                    .as_ref()
                    .is_some_and(|t| t.applied_ms.is_none() && !self.is_slot_trial(t))
            })
            && events.iter().any(|e| e.kind.is_mandatory_consult());
        let needed = parked_may_end
            || unclean_needs_knobs
            || events.iter().any(|e| changes_ceiling(&e.kind))
            || events.iter().any(|e| match &e.kind {
                EventKind::CandidateCrashed { .. } => true,
                EventKind::CandidatePromoted { values } => values.keys().any(is_boost_knob),
                _ => false,
            });
        if !needed {
            return Ok(Vec::new());
        }
        match self.hwd.knobs().await {
            Ok(knobs) => Ok(knobs),
            Err(e) if unclean_needs_knobs => Err(self.hwd_blocked(&e)),
            Err(e) => {
                eprintln!("brain: cannot look up the knobs of an event: {e}");
                Ok(Vec::new())
            }
        }
    }

    /// Notes one event of the daemon. After one that demands a consultation
    /// no trial goes on without it. A crash blames the values that moved
    /// away from stability from where `trial` began (or from what is kept,
    /// without a trial); the rest are recorded as interrupted. Values of a
    /// knob that cannot be looked up are all blamed.
    pub(super) fn take_event(
        &mut self,
        event: &Event,
        knobs: &[KnobState],
        trial: Option<&PendingTrial>,
        blame_recheck: bool,
    ) {
        if let Some(session) = &mut self.session {
            session.last_event_seq = Some(event.seq);
        }
        if casts_doubt(&event.kind) {
            self.void_progress();
        }
        if is_crash(event) {
            self.pass_over_left_behind(event);
        }
        if self.take_reference_event(event, knobs) {
            return;
        }
        let attempted = self.take_crashed_attempt(event, knobs);
        self.note_attempt_over(event);
        // A ceiling changed or was set aside: what is kept was tested under
        // the old one.
        let tested = match (&event.kind, &mut self.session) {
            (EventKind::CandidatePromoted { values }, Some(session)) => session
                .rechecked_promotes
                .iter()
                .position(|promoted| promoted == values)
                .map(|at| session.rechecked_promotes.remove(at))
                .is_some(),
            _ => false,
        };
        if changes_ceiling(&event.kind) && !tested {
            self.mark_co_recheck_due(knobs);
        }
        // The daemon put a knob back to factory because its saved value was
        // out of range, as it does for a raised one under another goal.
        if let EventKind::LkgOutOfRange { knob, .. } = &event.kind
            && is_boost_knob(knob)
            && let Some(session) = &mut self.session
        {
            session.forget_boost_gain();
        }
        let reason = match &event.kind {
            EventKind::CandidateCrashed { .. }
                if attempted.is_none()
                    && event.candidate_id.is_some()
                    && self.session.as_ref().is_some_and(|session| {
                        session.last_judged_candidate_id == event.candidate_id
                    }) =>
            {
                Some(ConsultReason::Crash)
            }
            EventKind::CandidateCrashed { values } => {
                let matching_trial = attempted.as_ref().or(trial.filter(|t| {
                    event.candidate_id.is_none() || t.candidate_id == event.candidate_id
                }));
                if let Some(t) = matching_trial
                    && t.limit_trial
                    && self.real_hardware
                {
                    // Outcome and blame of a limit trial come from the stored
                    // trial, not the daemon event (which is empty when the
                    // candidate equals the kept values).
                    self.blame_limit_failure(t, knobs, TrialOutcome::Crashed);
                    self.note_limit_verdict(t);
                    self.note_gpu_power_failure(t, knobs, TrialOutcome::Crashed);
                } else {
                    // The only record of the trial that crashed.
                    let changes: Vec<_> = values
                        .iter()
                        .map(|(knob, &value)| KnobChange {
                            knob: knob.clone(),
                            value,
                        })
                        .collect();
                    let (blamed, others): (Vec<_>, Vec<_>) = changes.into_iter().partition(|c| {
                        let Some(state) = knobs.iter().find(|k| k.spec.id == c.knob) else {
                            return true;
                        };
                        let base = matching_trial
                            .and_then(|t| t.base.get(&c.knob))
                            .unwrap_or(&state.lkg);
                        moved_away(&state.spec, *base, c.value)
                    });
                    self.record_trials(&blamed, TrialOutcome::Crashed);
                    self.record_trials(&others, TrialOutcome::Interrupted);
                    if let Some(t) = matching_trial {
                        self.note_gpu_power_failure(t, knobs, TrialOutcome::Crashed);
                    }
                }
                self.note_verdict(event.candidate_id.as_deref());
                // A limit trial whose candidate crashed is over; a crash of
                // another is none of its doing.
                if attempted.is_none()
                    && matching_trial.is_some()
                    && let Some(session) = &mut self.session
                {
                    session.take_trial();
                } else {
                    self.forget_trial(values);
                }
                Some(ConsultReason::Crash)
            }
            EventKind::UncleanBootAtLkg { .. } => {
                let session = self.session.as_ref();
                let testing = session.is_some_and(|s| s.co_recheck_running);
                let due = self.real_hardware && session.is_some_and(|s| s.co_recheck);
                if blame_recheck && (testing || due) {
                    self.blame_recheck_crash(knobs);
                }
                if blame_recheck && self.real_hardware {
                    self.blame_kept_values(knobs, testing);
                }
                self.forget_trial(&BTreeMap::new());
                Some(ConsultReason::Crash)
            }
            // Also seen here when the daemon was not stopped any more by the
            // time it was looked at.
            EventKind::FactoryReset => {
                if let Some(session) = &mut self.session {
                    session.drop_plan();
                    session.forget_boost_gain();
                    if self.real_hardware {
                        session.forget_kept_co();
                    }
                }
                None
            }
            // It drops what is kept, as a factory reset does.
            EventKind::GuardAcknowledged if self.real_hardware => {
                if let Some(session) = &mut self.session {
                    session.forget_kept_co();
                }
                None
            }
            // What the daemon keeps is what the brain's own verdict did not
            // reach if the reply of the promote was lost, or somebody kept it
            // by hand. A kept ceiling puts the kept values to the test again
            // (above), and a boost raise nobody judged by the clock it
            // reached stops the climb, as one without a reading does.
            EventKind::CandidatePromoted { values } => {
                // The next step looks at what is kept now.
                if values.keys().any(|id| co_core_of(id).is_some()) {
                    self.seen_noted = false;
                }
                if let Some(session) = &mut self.session {
                    let judged = session
                        .judged_promotes
                        .iter()
                        .position(|promoted| promoted == values);
                    if let Some(at) = judged {
                        session.judged_promotes.remove(at);
                    }
                    // A knob that cannot be looked up counts as raised.
                    let raised = values.iter().any(|(id, &value)| {
                        is_boost_knob(id)
                            && knobs
                                .iter()
                                .find(|k| &k.spec.id == id)
                                .is_none_or(|k| raises_boost(k.factory, k.factory, value))
                    });
                    if judged.is_none() && raised {
                        session.boost_plateau = true;
                    }
                }
                None
            }
            // Our own doing.
            EventKind::GoalChanged { .. } => return,
            EventKind::ThermalTrip { cooling, .. } => {
                if !self.end_tripped_limit_trial(event) {
                    self.drop_overheated_trial(event);
                }
                // Fan values that were on while it overheated are failures,
                // whether or not a trial had set them.
                let overheated: Vec<_> = cooling
                    .iter()
                    .flat_map(|(knob, values)| {
                        values.iter().map(|&value| KnobChange {
                            knob: knob.clone(),
                            value,
                        })
                    })
                    .collect();
                self.record_trials(&overheated, TrialOutcome::Overheated);
                Some(ConsultReason::Thermal)
            }
            // Not a mandatory consultation by kind: that would also fail a
            // trial, which the events around it already judge.
            EventKind::CoolingRestored { emergency, .. } => Some(match emergency {
                CoolingEmergency::Overheat => ConsultReason::Thermal,
                CoolingEmergency::TemperatureUnreadable => ConsultReason::ErrorEvent,
            }),
            // A limit trial whose value could not be written ends with that;
            // the model is told so, which is the consultation this asks for.
            EventKind::ReadbackMismatch { knob, wrote, .. }
                if self.unwritten_knob(event).is_some() || self.told_unwritten(knob, *wrote) =>
            {
                if let Some(knob) = self.unwritten_knob(event) {
                    self.end_unwritten(Some(&knob));
                }
                None
            }
            kind if kind.is_mandatory_consult() => {
                self.drop_trial(TrialOutcome::Interrupted);
                self.is_news(kind).then_some(ConsultReason::ErrorEvent)
            }
            _ => None,
        };
        if let Some(session) = &mut self.session {
            if let Some(reason) = reason {
                add_reason(&mut session.pending_reasons, reason);
            }
            session.pending_events.push(EventBrief::from(&event.kind));
            let over = session
                .pending_events
                .len()
                .saturating_sub(MAX_PENDING_EVENTS);
            session.pending_events.drain(..over);
        }
    }

    /// The first look into the log of a new boot also finds what `crash` left
    /// in the registers of the processor, which the kernel logs as it starts.
    /// That is no second failure: the crash is blamed for it, and what is kept
    /// now was not on yet. The daemon notes a crash before it applies anything.
    fn pass_over_left_behind(&mut self, crash: &Event) {
        let (boot, now) = (self.bench.boot_id(), self.clock.now_unix_ms());
        if let Some(session) = &mut self.session
            && self.real_hardware
            && boot.is_some()
            && session.heard_in.is_some()
            && session.heard_in != boot
        {
            let noted = crash.at_unix_ms.min(now).saturating_add(1);
            session.last_check_ms = session.last_check_ms.max(noted);
        }
    }

    /// Whether the model is to be asked at once over the report `event`. A
    /// value that cannot be written may be reported at every start of the
    /// daemon: the same again is only shown when the model is next asked.
    fn is_news(&mut self, event: &EventKind) -> bool {
        let repeats = matches!(
            event,
            EventKind::ReadbackMismatch { .. } | EventKind::RevertFailed { .. }
        );
        let Some(session) = self
            .session
            .as_mut()
            .filter(|_| self.real_hardware && repeats)
        else {
            return true;
        };
        let news = !session.told_reports.contains(event);
        if news {
            session.told_reports.push(event.clone());
            let surplus = session
                .told_reports
                .len()
                .saturating_sub(MAX_PENDING_EVENTS);
            session.told_reports.drain(..surplus);
        }
        news
    }

    /// The computer went down with nothing but the kept values on, so each of
    /// them that is beyond factory may be the cause and is owed one step back:
    /// a raised boost, and the curve-optimizer values unless the crash came
    /// while they were under `test`, which blames those it loaded. A value
    /// that is owed a step already gets no second one, and a lowered limit
    /// makes the computer no less stable. A power cut looks the same and
    /// costs the same step.
    pub(super) fn blame_kept_values(&mut self, knobs: &[KnobState], test: bool) {
        let boost = |k: &&KnobState| is_boost_knob(&k.spec.id) && k.lkg > k.factory;
        let mut kept: Vec<KnobChange> = knobs
            .iter()
            .filter(boost)
            .map(|k| KnobChange {
                knob: k.spec.id.clone(),
                value: k.lkg,
            })
            .collect();
        if !test && let Some(session) = &self.session {
            let offered = |id: &KnobId| knobs.iter().any(|k| k.spec.id == *id);
            let seen = session.co_seen.iter().map(SeenCo::change);
            let mut cores: Vec<KnobChange> = seen.filter(|c| !offered(&c.knob)).collect();
            cores.extend(tuned_changes(knobs));
            cores.retain(|c| session.co_was_on(&c.knob));
            kept.extend(cores);
        }
        for change in &kept {
            self.owe_step_back(&change.knob, change.value, TrialOutcome::Crashed);
        }
    }

    /// Blames a crash during the kept-value re-test, or while it is due, on
    /// the kept values, owing one step back for each and ending the re-test so
    /// it is not repeated, unless a limit changed while it ran. A running test
    /// is blamed on the values it loaded. One still due is blamed on what
    /// `knobs` say is kept, and on the stored value of a knob that is not
    /// offered. With neither, it stays due.
    fn blame_recheck_crash(&mut self, knobs: &[KnobState]) {
        let Some(session) = &mut self.session else {
            return;
        };
        let mut kept = session.co_recheck_kept.clone();
        if !session.co_recheck_running {
            // Also what is due and could not be stored when it became so.
            kept = session.co_away(|_| false);
            note_kept_co(&mut kept, knobs);
            kept.retain(|c| !session.co_recheck_done.contains(&c.knob));
            // What the boot that crashed was seen without was not on: it
            // stays due.
            let (on, off) = kept.into_iter().partition(|c| session.co_was_on(&c.knob));
            kept = on;
            session.co_recheck_kept.clone_from(&kept);
            session.co_recheck_absent = off;
        } else if kept.is_empty() {
            kept = tuned_changes(knobs);
        }
        for change in &kept {
            self.owe_step_back(&change.knob, change.value, TrialOutcome::Crashed);
        }
        // The simulator's brain ends the test with any such crash.
        let known = !self.real_hardware
            || !kept.is_empty()
            || self
                .session
                .as_ref()
                .is_some_and(|s| !s.co_recheck_absent.is_empty())
            || knobs
                .iter()
                .any(|k| k.spec.id.as_str().starts_with("cpu.co."));
        if let Some(session) = &mut self.session {
            // After a limit that changed during the test, what it had tested
            // counts no more, and each value is still to be tested.
            if known && !session.co_recheck_reopened {
                session.finish_recheck();
            } else {
                session.clear_recheck_mark();
            }
        }
    }

    /// Makes the test of the kept values due, and stores what is kept: a
    /// crash before the test is blamed on it whatever the daemon offers then.
    /// While a test runs, the values it loaded stay.
    fn mark_co_recheck_due(&mut self, knobs: &[KnobState]) {
        if let Some(session) = &mut self.session {
            session.make_recheck_due();
            if !session.co_recheck_running {
                note_kept_co(&mut session.co_recheck_kept, knobs);
            }
        }
    }

    /// The pending trial is gone over a crash that is not its own; a limit
    /// trial of the slot waits again. `crashed` are the values the crash is
    /// recorded for: a trial of nothing else has its record.
    fn forget_trial(&mut self, crashed: &BTreeMap<KnobId, i32>) {
        let its_own = self.session.as_ref().and_then(|s| s.trial.as_ref());
        let its_own = its_own.is_some_and(|t| {
            let mut changes = t.changes.iter();
            changes.all(|c| crashed.get(&c.knob) == Some(&c.value))
        });
        if !its_own {
            self.end_waiting_trial(NotRunReason::ComputerCrashed);
        } else if !self.return_to_slot()
            && let Some(session) = &mut self.session
        {
            session.take_trial();
        }
    }

    /// Ends the pending trial, recording its values with `outcome`. A limit
    /// trial of the slot waits again instead, unless it was on the hardware
    /// for what ends it: an interruption is not its own doing.
    fn drop_trial(&mut self, outcome: TrialOutcome) {
        self.drop_trial_over(outcome, None);
    }

    /// Something orderly cut the attempt of the pending trial, as a restart of
    /// the computer or of the brain: one that keeps its finished runs goes on
    /// with those that are left, and any other ends.
    fn drop_cut_trial(&mut self) {
        let trial = self.session.as_ref().and_then(|s| s.trial.clone());
        let trial = trial.filter(|t| self.real_hardware && !t.limit_trial);
        let Some(trial) = trial else {
            return self.drop_trial(TrialOutcome::Interrupted);
        };
        if !self.keeps_progress(&trial) {
            self.tell_untried(&trial, NotRunReason::TakenBack, false);
            return self.drop_trial(TrialOutcome::Interrupted);
        }
        self.record_trials(&trial.changes, TrialOutcome::Interrupted);
        self.note_verdict(trial.candidate_id.as_deref());
        self.retire_attempt();
    }

    /// [`Executor::drop_trial`] over a temperature limit that tripped.
    fn drop_overheated_trial(&mut self, trip: &Event) {
        self.drop_trial_over(TrialOutcome::Thermal, Some(trip));
    }

    fn drop_trial_over(&mut self, outcome: TrialOutcome, trip: Option<&Event>) {
        if self.end_parked_by_error() {
            return;
        }
        let cut = self
            .session
            .as_ref()
            .and_then(|s| s.trial.as_ref())
            .filter(|t| self.is_slot_trial(t))
            .filter(|t| outcome == TrialOutcome::Interrupted || t.applied_ms.is_none())
            .cloned();
        if let Some(trial) = cut {
            if trial.applied_ms.is_some() {
                self.record_trials(&trial.changes, outcome);
                self.note_verdict(trial.candidate_id.as_deref());
            }
            self.return_to_slot();
            return;
        }
        if let Some(trial) = self.session.as_mut().and_then(|s| s.take_trial()) {
            if let Some(trip) = trip {
                self.record_overheat(&trial, slow_fan_in([trip]));
            } else {
                self.record_trials(&trial.changes, outcome);
                self.note_limit_verdict(&trial);
            }
            self.note_verdict(trial.candidate_id.as_deref());
        }
    }
}
