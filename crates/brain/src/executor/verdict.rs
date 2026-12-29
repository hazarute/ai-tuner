//! What a finished test run says about the candidate.

use aituner_ai::{
    ConsultReason, Measured, NotRunReason, RejectReason, Rejected, TrialOutcome, is_boost_knob,
    raises_boost,
};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::limits::moved_away;
use aituner_schema::{ApiError, Event, EventKind, KnobId, KnobState, Rejection, RevertReason};

use super::consult::finish;
use super::deaths::slow_fan_in;
use super::progress::casts_doubt;
use super::recheck::note_kept_co;
use super::reconcile::is_crash;
use super::slot_ends::ends_attempt;
use super::trial::Attempt;
use super::{Executor, GPU_POWER_LIMIT, add_reason, is_ceiling};
use crate::bench::{Interrupt, LoadFault, Observation};
use crate::hwd_client::HwdError;
use crate::store::{PendingTrial, Session, StepBackTarget};

/// The least a boost step has to add to the reached clock for another one to
/// follow.
const BOOST_GAIN_MIN_MHZ: i32 = 10;

impl Executor {
    /// Ends a trial whose run saw a wrong computation, a crash of the load or
    /// a hardware error.
    pub(super) fn condemn(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        seen: &Observation,
        run_began_ms: u64,
    ) {
        self.record_window(&seen.window);
        // A stop that is waiting must be stored before the daemon is asked.
        let stopping = self.inbox.stop_queued();
        if let Some(session) = &mut self.session {
            session.user_stopped |= stopping;
        }
        self.fail_trial(
            trial,
            knobs,
            seen.load_fault().as_ref(),
            &seen.kernel_errors,
            run_began_ms,
        );
    }

    /// Looks for hardware errors logged since the candidate went on, which
    /// also covers the time between and after the runs. Asked before anything
    /// else is made of the end of an attempt. `false` means the log spoke
    /// against the candidate or could not be read, and the trial is over.
    pub(super) async fn clear_of_errors(&mut self, on: Attempt<'_>) -> bool {
        let began = self.clock.now_unix_ms();
        let read = self.bench.errors_since(on.applied_ms).await;
        if matches!(&read, Ok(errors) if errors.is_empty()) {
            return true;
        }
        // A stop that is waiting must be stored before the daemon is asked.
        let stopping = self.inbox.stop_queued();
        if let Some(session) = &mut self.session {
            session.user_stopped |= stopping;
        }
        match read {
            Ok(errors) => {
                self.fail_trial(on.trial, on.knobs, None, &errors, began);
            }
            // As little a verdict as a run that could not be made.
            Err(e) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                self.void_progress();
                self.break_trial(ConsultReason::ErrorEvent, NotRunReason::LogUnreadable);
            }
        }
        false
    }

    /// Judges a run that saw no error of its own. `true` if nothing else
    /// speaks against the candidate and no command waits.
    pub(super) async fn judge(&mut self, on: Attempt<'_>, seen: Observation) -> bool {
        let trial = on.trial;
        self.record_window(&seen.window);
        let since = self.session.as_ref().and_then(|s| s.last_event_seq);
        // The status first: the events behind what it shows are logged then.
        let looked = match self.hwd.status().await {
            Ok(status) => {
                let events = self.heard_since(since.unwrap_or(status.last_event_seq));
                events.await.map(|events| (status, events))
            }
            Err(e) => Err(e),
        };
        let (status, events) = match looked {
            Ok(looked) => looked,
            // The trial stays for the reconciliation to deal with.
            Err(e) => {
                if self.clear_of_errors(on).await {
                    self.wait(self.hwd_blocked(&e)).await;
                }
                return false;
            }
        };
        // Asked first: taking up the events ends the attempt they speak of.
        // A temperature trip among them says more than the write that failed.
        let tripped = events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ThermalTrip { .. }));
        let unwritten = events
            .iter()
            .find_map(|e| self.unwritten_knob(e))
            .filter(|_| !tripped);
        if let Some(knob) = unwritten {
            if self.clear_of_errors(on).await {
                self.note_verdict(trial.candidate_id.as_deref());
                // Ended first: with that to be told, the event of the failed
                // write asks for no consultation of its own.
                self.end_unwritten(Some(&knob));
                for event in &events {
                    self.take_event(event, on.knobs, None, false);
                }
                self.revert_trial_candidate().await;
            }
            return false;
        }
        if !self.note_events_of_trial(trial, on.knobs, &events) {
            return false;
        }

        if seen.interrupted == Some(Interrupt::HwdReverted)
            || status.candidate_id != trial.candidate_id
            || !status.candidate_active
        {
            if !self.clear_of_errors(on).await {
                return false;
            }
            self.note_verdict(trial.candidate_id.as_deref());
            // The computer slept under a candidate that was only waiting for
            // use or running an idle test: nothing was learnt about the values,
            // and nobody is asked. It is put off like any other.
            let idle_test = self.is_idle_test();
            let slept = (self.extending || idle_test)
                && events.iter().any(|e| {
                    matches!(
                        e.kind,
                        EventKind::CandidateReverted {
                            reason: RevertReason::Sleep
                        }
                    )
                });
            if slept {
                if idle_test {
                    let remaining = self.remaining_lacking(on.trial);
                    // Set before the deferral publishes the status, which reads it.
                    self.idle_rearm = self.gate.as_ref().is_some_and(|g| g.is_idle());
                    self.defer_trial(on, Some(remaining), on.trial.lacking_whole);
                } else {
                    self.defer_trial(on, on.trial.lacking_cores.clone(), on.trial.lacking_whole);
                }
                return false;
            }
            let thermal = events
                .iter()
                .any(|e| matches!(e.kind, EventKind::ThermalTrip { .. }));
            let asleep = events.iter().any(|e| {
                matches!(
                    e.kind,
                    EventKind::CandidateReverted {
                        reason: RevertReason::Sleep
                    }
                )
            });
            if thermal {
                self.record_overheat(trial, slow_fan_in(&events));
                self.end_trial(ConsultReason::Thermal);
            } else if asleep && self.return_to_slot() {
                // The computer slept under a limit trial: nothing was learnt
                // and nobody is asked.
            } else if asleep && self.keeps_progress(trial) {
                // Nor under another trial that goes on with its runs.
                self.retire_attempt();
            } else if let Some(ended) =
                self.daemon_ended_under(trial.candidate_id.as_deref(), &events, &status)
            {
                self.repeat_after_end(ended, &trial.changes);
            } else {
                self.record_trials(&trial.changes, TrialOutcome::Interrupted);
                // A daemon that keeps taking the candidate back would have
                // the model asked about every trial.
                self.break_recorded(ConsultReason::Interrupted, NotRunReason::TakenBack);
            }
            return false;
        }
        let demanding = events.iter().any(|e| {
            e.kind.is_mandatory_consult() && !matches!(e.kind, EventKind::GoalChanged { .. })
        });
        // A limit trial whose own run saw nothing is not judged by an event
        // of the daemon that says nothing about its values.
        let foreign = demanding
            && self.running_limit_trial()
            && !seen.shows_error()
            && !events
                .iter()
                .any(|e| matches!(e.kind, EventKind::ThermalTrip { .. }));
        if foreign {
            if self.clear_of_errors(on).await {
                self.return_to_slot();
                self.note_foreign_end(&trial.changes);
            }
            false
        } else if demanding {
            let began = self.clock.now_unix_ms();
            if self.clear_of_errors(on).await {
                self.fail_trial(
                    trial,
                    on.knobs,
                    seen.load_fault().as_ref(),
                    &seen.kernel_errors,
                    began,
                );
            }
            false
        } else if self.inbox.is_pending() {
            self.give_way(on).await;
            false
        } else {
            true
        }
    }

    /// Whether a temperature limit tripped under the candidate whose run the
    /// user's return cut short: that is what the attempt ends with then, and it
    /// is ended here. `None` where the daemon does not say; a trial that is
    /// still there is ended by the event itself.
    pub(super) async fn tripped_meanwhile(&mut self, on: Attempt<'_>) -> Option<bool> {
        if !self.real_hardware {
            return Some(false);
        }
        let since = self.session.as_ref()?.last_event_seq?;
        let events = match self.heard_since(since).await {
            Ok(events) => events,
            Err(e) => {
                eprintln!("brain: {e}");
                return None;
            }
        };
        let trip = |e: &Event| matches!(e.kind, EventKind::ThermalTrip { .. });
        if !events.iter().any(trip) {
            return Some(false);
        }
        self.note_events_of_trial(on.trial, on.knobs, &events);
        self.note_verdict(on.trial.candidate_id.as_deref());
        self.record_overheat(on.trial, slow_fan_in(&events));
        self.end_trial(ConsultReason::Thermal);
        self.revert_trial_candidate().await;
        Some(true)
    }

    /// Notes what the daemon logged during the run. `false` means the trial
    /// is gone with it, as after a factory reset.
    fn note_events_of_trial(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        events: &[Event],
    ) -> bool {
        // Out of the way, so that the events do not record it as well.
        if let Some(session) = &mut self.session {
            session.trial = None;
        }
        for event in events {
            self.take_event(event, knobs, Some(trial), false);
        }
        let crashed = events.iter().any(is_crash);
        let Some(session) = &mut self.session else {
            return false;
        };
        let planned = session.plan.is_some();
        let goes_on = !crashed && planned;
        let mut trial = trial.clone();
        if events.iter().any(|e| ends_attempt(&trial, e)) {
            trial.attempt = None;
        }
        session.trial = Some(trial.clone());
        if events.iter().any(|e| casts_doubt(&e.kind)) {
            self.void_progress();
        }
        // A crash of its own candidate, or a plan that is gone, ends it; a
        // limit trial waits again after any other.
        let own_crash = events.iter().any(|e| {
            matches!(e.kind, EventKind::CandidateCrashed { .. })
                && (e.candidate_id.is_none() || e.candidate_id == trial.candidate_id)
        });
        if !goes_on
            && (own_crash || !planned || !self.return_to_slot())
            && let Some(session) = &mut self.session
        {
            session.take_trial();
        }
        goes_on
    }

    /// Ends the trial as failed and marks a candidate still on the hardware.
    /// Only a value that moved away from stability can be blamed.
    pub(super) fn fail_trial(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        fault: Option<&LoadFault>,
        errors: &[KernelError],
        look_began_ms: u64,
    ) {
        self.void_progress();
        let kind = |wanted: fn(&KernelErrorKind) -> bool| errors.iter().any(|e| wanted(&e.kind));
        let (outcome, note) = if let Some(fault) = fault {
            let note = match fault.outcome {
                TrialOutcome::LoadCrashed => "load crashed",
                _ => "wrong computation",
            };
            (fault.outcome, note)
        } else if kind(|k| matches!(k, KernelErrorKind::Mce)) {
            (TrialOutcome::Mce, "machine check")
        } else if kind(|k| matches!(k, KernelErrorKind::NvidiaXid { .. })) {
            (TrialOutcome::NvidiaXid, "GPU driver error")
        } else {
            (TrialOutcome::Interrupted, "hardware daemon event")
        };
        if self.real_hardware
            && trial.limit_trial
            && (fault.is_some() || outcome == TrialOutcome::Mce)
        {
            let mut named = self.cores_named(errors);
            if let Some(fault) = fault {
                named.extend(self.cpus_to_cores(&fault.cpus));
            }
            let under_test: Vec<KnobId> = trial.changes.iter().map(|c| c.knob.clone()).collect();
            let mut blameable_trial_named = false;
            let mut blameable_kept_named: Vec<(KnobId, i32)> = Vec::new();
            let mut softened: Vec<(KnobId, i32)> = Vec::new();
            let mut kept_under_factory_trial: Vec<(KnobId, i32)> = Vec::new();
            for n in &named {
                let name = format!("cpu.co.core{n}");
                if let Some(change) = trial.changes.iter().find(|c| c.knob.as_str() == name) {
                    let factory = trial.limit_factory.get(&change.knob).copied().or_else(|| {
                        knobs
                            .iter()
                            .find(|k| k.spec.id == change.knob)
                            .map(|k| k.factory)
                    });
                    let kept = trial
                        .limit_kept
                        .iter()
                        .find(|c| c.knob == change.knob)
                        .map(|c| c.value)
                        .or_else(|| {
                            knobs
                                .iter()
                                .find(|k| k.spec.id == change.knob)
                                .map(|k| k.lkg)
                        });
                    if factory.is_none_or(|f| change.value < f) {
                        blameable_trial_named = true;
                        // A kept value further out than the one that failed
                        // goes back too.
                        if kept.is_some_and(|kept| kept < change.value) {
                            softened.push((change.knob.clone(), change.value));
                        }
                    } else if let Some(kept) = kept
                        && factory.is_some_and(|f| kept < f)
                    {
                        // The core failed even at factory: what is kept of it
                        // is not to be trusted either.
                        kept_under_factory_trial.push((change.knob.clone(), kept));
                    }
                    continue;
                }
                let kept = trial
                    .limit_kept
                    .iter()
                    .find(|c| c.knob.as_str() == name)
                    .map(|c| (c.knob.clone(), c.value))
                    .or_else(|| {
                        knobs
                            .iter()
                            .find(|k| {
                                k.spec.id.as_str() == name && moved_away(&k.spec, k.factory, k.lkg)
                            })
                            .map(|k| (k.spec.id.clone(), k.lkg))
                    });
                if let Some(entry) = kept {
                    blameable_kept_named.push(entry);
                }
            }
            if blameable_trial_named
                || !blameable_kept_named.is_empty()
                || !kept_under_factory_trial.is_empty()
            {
                let mut direct_failed = Vec::new();
                let mut direct_interrupted = Vec::new();
                for c in &trial.changes {
                    if is_ceiling(&c.knob) {
                        direct_failed.push(c.clone());
                    } else if c.knob.as_str().starts_with("cpu.co.") {
                        let factory = trial.limit_factory.get(&c.knob).copied().or_else(|| {
                            knobs
                                .iter()
                                .find(|k| k.spec.id == c.knob)
                                .map(|k| k.factory)
                        });
                        if factory.is_none_or(|f| c.value < f) {
                            direct_failed.push(c.clone());
                        } else {
                            direct_interrupted.push(c.clone());
                        }
                    }
                }
                self.record_trials(&direct_failed, outcome);
                self.record_trials(&direct_interrupted, TrialOutcome::Interrupted);
                self.record_other_changes(trial, knobs, outcome);
                for (knob, value) in softened {
                    // A margin's worth: one step would stay within it.
                    self.queue_owed_step_back(&knob, value, StepBackTarget::Margin);
                }
                for (knob, value) in kept_under_factory_trial {
                    self.owe_step_back_with(&knob, value, outcome, StepBackTarget::Margin);
                }
                for (knob, value) in blameable_kept_named {
                    if !under_test.contains(&knob)
                        && !self.all_of_left_values(&knob, knobs, fault, errors)
                    {
                        self.owe_step_back(&knob, value, outcome);
                    }
                }
                let tested: Vec<KnobState> = knobs
                    .iter()
                    .filter(|k| under_test.contains(&k.spec.id))
                    .cloned()
                    .collect();
                self.owe_named_cores(errors, &tested, &under_test);
            } else {
                self.blame_limit_failure(trial, knobs, outcome);
            }
        } else {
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
            // A machine check that names a kept core outside the trial was not
            // raised by the trial: that kept value is recorded and owed a step
            // back, and the trial's own values are blamed as above. Do not
            // blame CPU cores for a trial of the GPU power limit alone.
            let gpu_power_only = !trial.changes.is_empty()
                && trial
                    .changes
                    .iter()
                    .all(|c| c.knob.as_str() == GPU_POWER_LIMIT);
            if !gpu_power_only {
                let under_test: Vec<KnobId> =
                    trial.changes.iter().map(|c| c.knob.clone()).collect();
                self.owe_named_cores(errors, knobs, &under_test);
            }
        }
        if let Some(session) = &mut self.session {
            session.co_tried_failed(&trial.changes);
        }
        self.note_gpu_power_failure(trial, knobs, outcome);
        self.note_verdict(trial.candidate_id.as_deref());
        self.note_carried_out();
        self.note_limit_verdict(trial);
        self.learnt_from_trial();
        self.checked_log(look_began_ms, errors);
        self.end_trial(ConsultReason::ErrorEvent);
        if let Some(cleanup) = self
            .session
            .as_mut()
            .and_then(|s| s.candidate_cleanup.as_mut())
        {
            cleanup.failure_note = Some(note.into());
        }
    }

    /// Whether every one of `errors` that names the core of `id` is of a value
    /// that was on before the kept one, which is blamed for it. A wrong
    /// computation shows at once, and so does a crash.
    fn all_of_left_values(
        &mut self,
        id: &KnobId,
        knobs: &[KnobState],
        fault: Option<&LoadFault>,
        errors: &[KernelError],
    ) -> bool {
        let Some(knob) = knobs.iter().find(|k| &k.spec.id == id) else {
            return false;
        };
        let its: Vec<u64> = errors
            .iter()
            .filter(|e| {
                self.cores_named(std::slice::from_ref(e))
                    .iter()
                    .any(|n| id.as_str() == format!("cpu.co.core{n}"))
            })
            .map(|e| e.at_unix_ms)
            .collect();
        let of_kept = its
            .iter()
            .filter(|&&at| !self.blame_left_value(knob, at))
            .count();
        fault.is_none() && !its.is_empty() && of_kept == 0
    }

    /// Makes the candidate that passed the last-known-good setting. `measured`
    /// is what a limit trial was found to cost in speed. `knobs`
    /// are those it was applied over and `reached` is the highest clock a
    /// single core got to in its test.
    pub(super) async fn keep(
        &mut self,
        trial: PendingTrial,
        knobs: &[KnobState],
        reached: Option<i32>,
        measured: Option<&Measured>,
    ) {
        let Some(id) = trial.candidate_id.clone() else {
            self.break_trial(ConsultReason::Interrupted, NotRunReason::NotKept);
            return;
        };
        let error = match self.hwd.promote_owned(id).await {
            Ok(()) => return self.pass(&trial, knobs, reached, measured),
            Err(error) => error,
        };
        eprintln!("brain: cannot keep the candidate: {error}");
        self.note_verdict(trial.candidate_id.as_deref());
        match error {
            HwdError::Api(ApiError::KnobRejected {
                knob,
                rejection: rejection @ Rejection::MarginTooSmall { .. },
            }) => {
                self.refuse_by_daemon(&trial, &knob, rejection);
            }
            _ => {
                // Matching LKG values cannot prove who promoted them.
                self.record_trials(&trial.changes, TrialOutcome::Interrupted);
                self.break_recorded(ConsultReason::Interrupted, NotRunReason::NotKept);
            }
        }
    }

    /// A trial that got a verdict shows that its runs fit the user's pauses,
    /// and a limit trial that attempts can be carried out again.
    pub(super) fn note_limit_verdict(&mut self, trial: &PendingTrial) {
        let slot = self.is_slot_trial(trial);
        let keeps = self.keeps_progress(trial);
        if let Some(session) = &mut self.session {
            if slot {
                session.limit_break_asks = 0;
            }
            if keeps {
                session.returns_asked = false;
                session.returns_told.clear();
            }
        }
    }

    /// Ends a limit trial that costs more speed than is accepted: its other
    /// values were not judged.
    pub(super) fn end_too_slow(&mut self, trial: &PendingTrial, measured: &Measured) {
        let (limits, others): (Vec<_>, Vec<_>) = trial
            .changes
            .iter()
            .cloned()
            .partition(|c| is_ceiling(&c.knob));
        self.record_measured(&limits, TrialOutcome::TooSlow, Some(measured));
        self.record_trials(&others, TrialOutcome::Interrupted);
        self.note_verdict(trial.candidate_id.as_deref());
        self.note_carried_out();
        self.note_limit_verdict(trial);
        self.learnt_from_trial();
        self.end_trial(ConsultReason::TrialTooSlow);
    }

    fn pass(
        &mut self,
        trial: &PendingTrial,
        knobs: &[KnobState],
        reached: Option<i32>,
        measured: Option<&Measured>,
    ) {
        self.record_measured(&trial.changes, TrialOutcome::Passed, measured);
        self.forget_deaths(&trial.changes);
        self.note_verdict(trial.candidate_id.as_deref());
        self.note_carried_out();
        self.note_limit_verdict(trial);
        self.learnt_from_trial();
        // Kept are now the values of the trial.
        let mut now_kept = knobs.to_vec();
        for k in &mut now_kept {
            if let Some(c) = trial.changes.iter().find(|c| c.knob == k.spec.id) {
                k.lkg = c.value;
            }
        }
        let unfinished = self.not_to_be_finished(trial, &now_kept);
        let now = self.clock.now_unix_ms();
        if let Some(session) = &mut self.session {
            // The daemon's report of this promote is not news to the verdict.
            session.judged_promotes.push(
                trial
                    .changes
                    .iter()
                    .map(|c| (c.knob.clone(), c.value))
                    .collect(),
            );
            let surplus = session.judged_promotes.len().saturating_sub(8);
            session.judged_promotes.drain(..surplus);
            let raised = trial.changes.iter().any(|c| {
                is_boost_knob(&c.knob)
                    && trial.base.get(&c.knob).is_some_and(|&base| {
                        knobs
                            .iter()
                            .find(|k| k.spec.id == c.knob)
                            .is_none_or(|k| raises_boost(k.factory, base, c.value))
                    })
            });
            if raised {
                note_boost_step(session, reached);
            }
            // A changed ceiling puts the kept curve-optimizer values, which
            // were tested under the old one, to the test again.
            let moved = trial.changes.iter().any(|c| {
                is_ceiling(&c.knob) && trial.base.get(&c.knob).is_none_or(|&b| c.value != b)
            });
            if moved && trial.retests_co {
                // The runs of this trial were that test, and the daemon's
                // report of the promote is to ask for none either.
                session.rechecked_promotes.push(
                    trial
                        .changes
                        .iter()
                        .map(|c| (c.knob.clone(), c.value))
                        .collect(),
                );
                let surplus = session.rechecked_promotes.len().saturating_sub(8);
                session.rechecked_promotes.drain(..surplus);
            } else if moved {
                session.make_recheck_due();
            }
            if session.co_recheck && !session.co_recheck_running {
                // While the test is due only for a core that was away, a value
                // of another core that passed was tested under the limits of
                // now, as one is while no test is due.
                if self.real_hardware && !session.co_recheck_done.is_empty() {
                    for c in &trial.changes {
                        let new = c.knob.as_str().starts_with("cpu.co.")
                            && !session.co_recheck_done.contains(&c.knob)
                            && !session.co_recheck_kept.iter().any(|k| k.knob == c.knob);
                        if new {
                            session.co_recheck_done.push(c.knob.clone());
                        }
                    }
                }
                note_kept_co(&mut session.co_recheck_kept, &now_kept);
            }
            if self.real_hardware && trial.limit_trial {
                session.limit_crash_streak = 0;
            }
            // A lowering that passes says nothing about a raise.
            if trial.changes.iter().any(|c| {
                c.knob.as_str() == GPU_POWER_LIMIT
                    && trial
                        .base
                        .get(&c.knob)
                        .copied()
                        .or_else(|| knobs.iter().find(|k| k.spec.id == c.knob).map(|k| k.lkg))
                        .is_some_and(|kept| c.value > kept)
            }) {
                session.gpu_power_return_failures = 0;
            }
            for knob in &trial.done_after {
                if !unfinished.iter().any(|(k, ..)| k == knob) {
                    finish(session, knob.clone());
                }
            }
            session
                .pending_rejections
                .extend(
                    unfinished
                        .into_iter()
                        .map(|(knob, value, reason)| Rejected::MarkDone {
                            knob,
                            value,
                            reason,
                        }),
                );
            session.trial = None;
            session.end_co_tried(now);
            add_reason(&mut session.pending_reasons, ConsultReason::TrialPassed);
            self.note_seen(&now_kept);
        }
    }

    /// The knobs that `trial` was to finish and that may not be, now that its
    /// values are kept: a step toward factory passes also where it is still
    /// too slow. By the rule for a knob that is finished where it is kept.
    fn not_to_be_finished(
        &self,
        trial: &PendingTrial,
        now_kept: &[KnobState],
    ) -> Vec<(KnobId, i32, RejectReason)> {
        if trial.done_after.is_empty() || !self.is_slot_trial(trial) {
            return Vec::new();
        }
        let mut trials = self.store.trials().unwrap_or_else(|e| {
            eprintln!("brain: {e}");
            Vec::new()
        });
        // Those of this step are not stored yet.
        trials.extend(self.trial_records.iter().cloned());
        let Some(known) = self.known_limits(&trials, trial.max_slowdown_pct) else {
            return Vec::new();
        };
        let finals = trial.changes.iter();
        let finals = finals.filter(|c| trial.done_after.contains(&c.knob));
        finals
            .filter_map(|c| {
                let reason = known.finish_refusal(now_kept, &c.knob)?;
                Some((c.knob.clone(), c.value, reason))
            })
            .collect()
    }

    /// A trial was judged, passed or failed: the consultation that made it
    /// led to something, and the wait before the next one is the asked one
    /// again. A trial that ends without a verdict leaves the count as the
    /// decision left it; only a reason that ending gives (an error, an
    /// interruption) ends the count, at the consultation it brings, as any
    /// other reason does.
    fn learnt_from_trial(&mut self) {
        if let Some(session) = &mut self.session {
            session.idle_consults = 0;
        }
    }
}

/// Takes up what a kept boost raise reached: without a higher clock than
/// before, or without a reading, boost is not raised again.
fn note_boost_step(session: &mut Session, reached: Option<i32>) {
    match (session.boost_best_mhz, reached) {
        (_, None) => session.boost_plateau = true,
        (Some(best), Some(clock)) if clock < best.saturating_add(BOOST_GAIN_MIN_MHZ) => {
            session.boost_plateau = true;
        }
        (_, Some(clock)) => session.boost_best_mhz = Some(clock),
    }
}
