//! Keeping an eye on the computer once every phase is done: looking for
//! hardware errors and stepping a core back that raised one. None of it needs
//! a model, and it goes on while the model cannot be asked.

use std::collections::BTreeSet;
use std::time::Duration;

use aituner_ai::{ConsultReason, NotRunReason, TrialOutcome};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::limits::moved_away;
use aituner_schema::{
    ApiError, Direction, KnobChange, KnobId, KnobState, Rejection, Stage, WaitReason,
};

use crate::hwd_client::HwdError;
use crate::store::{CandidateCleanup, OwedStepBack, PendingTrial, Session, StepBackTarget};

use super::model::{Blocked, Hold};
use super::recheck::note_kept_co;
use super::{Executor, add_reason};

/// The longest pause between two readings of the knob list for a step back
/// that waits for its knob: a core that comes back has the value on.
const MAX_ABSENT_PAUSE: Duration = Duration::from_secs(5 * 60);

/// Whose doing a hardware error of a core is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// Of the kept value, which nothing further from factory came before.
    Kept,
    /// It may be of the kept value too, which was itself only just tried.
    KeptAsWell,
    /// Of a value further from factory that was on until a short time ago.
    Left,
}

impl Executor {
    /// Whether every phase of the plan has been gone through.
    pub(super) fn is_monitoring(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_monitoring())
    }

    /// One round of monitoring with nothing else to do: waits, looks and
    /// notes when the time the model asked for has come.
    pub(super) async fn monitor(&mut self) {
        let model_blocked = self.model_still_blocked();
        let reason = model_blocked
            .map(|blocked| blocked.reason)
            .or_else(|| self.use_wait_reason());
        match reason {
            Some(reason) => self.publish(Stage::Waiting, Some(reason)),
            None => self.publish(Stage::Monitoring, None),
        }
        let interval = self.cfg.monitor_interval;
        // Until the next look: the interval the model asked for, whatever
        // the pace makes of the wait for the consultation.
        let mut wait = self
            .until_next_round()
            .map_or(interval, |left| left.min(interval));
        // A block that ends before the round does not keep the model waiting
        // for the rest of it, as in `hold_back`.
        if let Some(Blocked {
            hold: Hold::For(delay),
            ..
        }) = model_blocked
        {
            wait = wait.min(delay);
        }
        if let Some(left) = self.until_gain() {
            wait = wait.min(left);
        }
        // A value still to be stepped back is not left on the hardware until
        // the next look.
        if self.absent_step_backs.is_none() && self.owed_step_backs() > 0 {
            wait = wait.min(self.cfg.hwd_retry);
        }
        let Some(woke) = self.sleep_for_absent(wait).await else {
            return;
        };
        if self.inbox.is_pending() {
            return;
        }
        if woke && (self.deferred_will_restart() || self.consult_wanted()) {
            // The use is there: the status stops saying it was missing.
            self.publish(Stage::Monitoring, None);
        }
        self.monitor_check().await;
        self.note_scheduled();
    }

    /// [`Executor::sleep_held`] until the next look. While a step back waits
    /// for a knob that is not offered, the list is read meanwhile, with longer
    /// and longer pauses: nothing else is asked and nothing stored for it.
    /// `None` once a step has to see to it.
    async fn sleep_for_absent(&mut self, wait: Duration) -> Option<bool> {
        let mut left = wait;
        while let Some(pause) = self.next_absent_pause(left) {
            left -= pause;
            let woke = self.sleep_held(pause).await;
            if woke || self.inbox.is_pending() {
                return Some(woke);
            }
            if self.absent_core_is_back().await {
                return None;
            }
        }
        Some(self.sleep_held(left).await)
    }

    /// How long to wait before the knob list is read for a core that a step
    /// back is owed for, if that is sooner than `left`.
    pub(super) fn next_absent_pause(&mut self, left: Duration) -> Option<Duration> {
        let (_, pause) = self.absent_step_backs.as_mut()?;
        let now = *pause;
        (now < left).then(|| {
            *pause = (now * 2).min(MAX_ABSENT_PAUSE);
            now
        })
    }

    /// Whether such a core is offered now, or that cannot be told: a step has
    /// to see to it.
    pub(super) async fn absent_core_is_back(&mut self) -> bool {
        match self.hwd.knobs().await {
            Ok(knobs) => self.step_back_offered(&knobs),
            Err(_) => true,
        }
    }

    /// Gives the consultation the model asked for its reason once its time
    /// has come and nothing else is waiting to be told.
    pub(super) fn note_scheduled(&mut self) {
        if self.consult_wanted()
            && let Some(session) = &mut self.session
            && session.pending_reasons.is_empty()
        {
            session.pending_reasons.push(ConsultReason::Scheduled);
        }
    }

    /// Waits because of `blocked`. The checks go on meanwhile: the wait ends at
    /// the next look, which is on the interval the model asked for and at the
    /// latest after a monitoring interval, or when the block ends if that is
    /// sooner.
    pub(super) async fn hold_back(&mut self, blocked: Blocked) {
        let planned = self.session.as_ref().is_some_and(|s| s.plan.is_some());
        if self.is_monitoring() || self.real_hardware && planned {
            self.wait_and_look(blocked).await;
        } else if self.real_hardware {
            self.wait_without_a_plan(blocked).await;
        } else {
            self.wait(blocked).await;
        }
    }

    /// Waits because the model cannot be asked, with the looks of
    /// [`Executor::hold_back`]: what they find is taken up as usual (a kept
    /// value that raised an error is stepped back, and the model is told when
    /// it can be asked). A retry that is due is not put off by the looks. A
    /// limit trial that may start needs no model and goes instead of the wait.
    pub(super) async fn hold_for_model(&mut self, blocked: Blocked) {
        if self.start_limit_trial(true).await {
            return;
        }
        if self.session.as_ref().is_some_and(|s| s.plan.is_some()) {
            self.wait_and_look(blocked).await;
        } else {
            self.hold_back(blocked).await;
        }
    }

    async fn wait_and_look(&mut self, blocked: Blocked) {
        self.publish(Stage::Waiting, Some(blocked.reason));
        let look = self.until_blocked_look();
        self.sleep(match blocked.hold {
            Hold::For(delay) => delay.min(look),
            Hold::UntilCommand => look,
        })
        .await;
        if !self.inbox.is_pending() {
            self.look_while_waiting().await;
        }
    }

    /// The look at the log that a wait was cut for. With a phase open it is
    /// made when it is due, and what it finds is told like an error in use.
    pub(super) async fn look_while_waiting(&mut self) {
        if self.is_monitoring() {
            return self.monitor_check().await;
        }
        if !self.until_blocked_look().is_zero() {
            return;
        }
        // The consultation stays unmade: its time is no reason of its own
        // while something else is waited for.
        self.check_for_errors(false).await;
        self.note_look();
    }

    /// A short pause before the next try, with the look at the log if it is due:
    /// what is tried again and again must not put it off.
    pub(super) async fn pause_and_look(&mut self) {
        self.sleep(self.cfg.hwd_retry).await;
        if !self.real_hardware || self.inbox.is_pending() || !self.until_blocked_look().is_zero() {
            return;
        }
        if self.session.as_ref().is_some_and(|s| s.plan.is_some()) {
            self.look_while_waiting().await;
        } else {
            self.look_without_a_plan().await;
        }
    }

    /// [`Executor::wait`] with looks at the log. Without a plan the next step
    /// would ask the model again, so the wait goes on after a look. What an
    /// earlier plan kept is still on the hardware.
    async fn wait_without_a_plan(&mut self, blocked: Blocked) {
        self.publish(Stage::Waiting, Some(blocked.reason));
        let mut left = match blocked.hold {
            Hold::For(delay) => Some(delay),
            Hold::UntilCommand => None,
        };
        while left.is_none_or(|left| !left.is_zero()) {
            let look = self.until_blocked_look();
            let now = left.map_or(look, |left| left.min(look));
            self.sleep(now).await;
            if self.inbox.is_pending() {
                return;
            }
            left = left.map(|left| left - now);
            self.look_without_a_plan().await;
        }
    }

    /// The look at the log that is due while there is no plan. A log that was
    /// never looked at holds errors from before there was anything to blame.
    pub(super) async fn look_without_a_plan(&mut self) {
        if !self.until_blocked_look().is_zero() {
            return;
        }
        if self.session.as_ref().is_some_and(|s| s.last_check_ms > 0) {
            let _ = self.look_at_log().await;
            // One that is owed since an earlier look.
            let _ = self.settle_step_backs().await;
        }
        self.note_look();
    }

    /// Notes that the log was looked at. Also where it could not be read, or
    /// the next look would be due at once and the loop would spin.
    fn note_look(&mut self) {
        if !self.inbox.is_pending() {
            let now = self.clock.now_unix_ms();
            if let Some(session) = &mut self.session {
                session.last_look_ms = now;
            }
        }
    }

    /// Reads what the daemon and the kernel logged since the last look.
    pub(super) async fn monitor_check(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        if let Some(seq) = session.last_event_seq {
            match self.heard_since(seq).await {
                Ok(events) => {
                    let _ = self.take_events(&events, false).await;
                    // Trials recorded for them must not be recorded again.
                    self.save();
                }
                // They stay in the log for the next look.
                Err(e) => eprintln!("brain: {e}"),
            }
        }
        self.look_at_log().await;
        self.note_look();
    }

    /// Reads what the kernel logged since the last look and takes up what it
    /// finds: kept values that raised a machine check are owed a step back
    /// and the model is to be consulted.
    pub(super) async fn look_at_log(&mut self) -> Look {
        let Some(since) = self.session.as_ref().map(|s| s.last_check_ms) else {
            return Look::Unread;
        };
        let started = self.clock.now_unix_ms();
        let read = self.bench.errors_since(since);
        let errors = match self.inbox.unless_command(read).await {
            None => return Look::Unread,
            Some(Ok(errors)) => errors,
            Some(Err(e)) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                return Look::Unread;
            }
        };
        if errors.is_empty() {
            self.checked_log(started, &errors);
            return Look::Clean;
        }
        if !self.take_up_errors(started, &errors, None).await {
            return Look::Unread;
        }
        // A trial still waiting is not applied over an error before the model
        // has heard of it.
        self.end_waiting_trial(NotRunReason::ErrorLogged);
        if let Some(session) = &mut self.session {
            add_reason(&mut session.pending_reasons, ConsultReason::Monitoring);
        }
        self.save();
        // What stays owed is seen to in the rounds that follow.
        let _ = self.settle_step_backs().await;
        Look::Errors
    }

    /// Marks the log as looked at, records every kept value that raised a
    /// machine check as failed and notes that it is to be stepped back: once
    /// for every core whose kept value is beyond factory, however many lines
    /// the log has about it. One save stores the three, so an error is never
    /// marked as seen without its record and what it asks for, and nothing
    /// that happens to the kept value later loses it. `false` leaves the log
    /// unmarked because what is kept cannot be read; the next look finds the
    /// errors again. With `known`, the kept values are those, and nothing is
    /// read.
    pub(super) async fn take_up_errors(
        &mut self,
        began_ms: u64,
        errors: &[KernelError],
        known: Option<&[KnobState]>,
    ) -> bool {
        if !errors.is_empty() {
            self.void_progress();
        }
        let named = !self.cores_named(errors).is_empty();
        let boot = self.bench.boot_id();
        let late = self.session.as_ref().is_some_and(|s| {
            let on = |t: &PendingTrial| {
                let mut at = errors.iter().map(|e| e.at_unix_ms);
                at.any(|at| t.progress.was_on(at, boot.as_deref()))
            };
            s.load_trial.as_ref().is_some_and(on)
        });
        if named || late {
            let read;
            let knobs = match known {
                Some(known) => known,
                None => {
                    read = match self.hwd.knobs().await {
                        Ok(knobs) => knobs,
                        Err(e) => {
                            eprintln!("brain: cannot step back: {e}");
                            return false;
                        }
                    };
                    &read
                }
            };
            let others = self.condemn_late(errors, knobs, began_ms);
            self.owe_named_cores(&others, knobs, &[]);
        }
        self.checked_log(began_ms, errors);
        true
    }

    /// The cores that machine checks of `errors` name. Core `n` is the one of
    /// the knob `cpu.co.core{n}`. The daemon takes that number from the CPU
    /// layout the brain reads too: the cores sorted by package and core id,
    /// numbered by position.
    pub(super) fn cores_named(&self, errors: &[KernelError]) -> BTreeSet<usize> {
        errors
            .iter()
            .filter(|e| matches!(e.kind, KernelErrorKind::Mce))
            .filter_map(|e| e.cpu)
            .filter_map(|cpu| {
                self.cores
                    .iter()
                    .position(|c| c.logical_cpus.contains(&cpu))
            })
            .collect()
    }

    /// Maps logical CPUs (e.g. `mismatch_cpus`) to physical core indices.
    pub(super) fn cpus_to_cores(&self, cpus: &[u32]) -> BTreeSet<usize> {
        cpus.iter()
            .filter_map(|cpu| self.cores.iter().position(|c| c.logical_cpus.contains(cpu)))
            .collect()
    }

    /// Records the kept value of every core that machine checks of `errors`
    /// name as failed and owes its step back, unless the error is of a value
    /// that was on before. Of the knobs in `except`, whose value under test is
    /// blamed in its own way, only one kept a short time ago is.
    pub(super) fn owe_named_cores(
        &mut self,
        errors: &[KernelError],
        knobs: &[KnobState],
        except: &[KnobId],
    ) {
        for error in errors {
            for n in self.cores_named(std::slice::from_ref(error)) {
                let name = format!("cpu.co.core{n}");
                let Some(knob) = knobs.iter().find(|k| k.spec.id.as_str() == name) else {
                    continue;
                };
                let whose = self.whose_error(knob, error.at_unix_ms);
                let kept = match except.contains(&knob.spec.id) {
                    true => whose == Whose::KeptAsWell,
                    false => !self.blame_left_value(knob, error.at_unix_ms),
                };
                if kept {
                    self.owe_kept_value(knob, TrialOutcome::Mce);
                }
            }
        }
    }

    /// Whose doing an error of the core of `knob` is that shows in the log at
    /// `at_ms`: the kernel finds a corrected one minutes after it was raised.
    pub(super) fn whose_error(&self, knob: &KnobState, at_ms: u64) -> Whose {
        let boot = self.bench.boot_id();
        let tried = self.session.iter().flat_map(|s| &s.tried_co);
        let mut whose = Whose::Kept;
        for tried in tried.filter(|t| t.change.knob == knob.spec.id) {
            if !tried.on.covers(at_ms, boot.as_deref()) {
                continue;
            }
            if tried.change.value == knob.lkg {
                return Whose::KeptAsWell;
            }
            if moved_away(&knob.spec, knob.lkg, tried.change.value) {
                whose = Whose::Left;
            }
        }
        whose
    }

    /// Blames an error of the core of `knob` that shows at `at_ms` on the
    /// values that were on before the kept one and are further from factory,
    /// each recorded once. `false` if it is of what is kept.
    pub(super) fn blame_left_value(&mut self, knob: &KnobState, at_ms: u64) -> bool {
        let whose = self.whose_error(knob, at_ms);
        if whose == Whose::Kept {
            return false;
        }
        let boot = self.bench.boot_id();
        let mut failed = Vec::new();
        for tried in self.session.iter_mut().flat_map(|s| &mut s.tried_co) {
            if tried.change.knob == knob.spec.id
                && moved_away(&knob.spec, knob.lkg, tried.change.value)
                && tried.on.covers(at_ms, boot.as_deref())
                && !std::mem::replace(&mut tried.failed, true)
            {
                failed.push(tried.change.clone());
            }
        }
        self.record_trials(&failed, TrialOutcome::Mce);
        whose == Whose::Left
    }

    /// Notes that the kept value of `knob`, which failed, is off from now on.
    fn note_left(&mut self, knob: &KnobState) {
        let (boot, now) = (self.bench.boot_id(), self.clock.now_unix_ms());
        if self.real_hardware
            && let Some(session) = &mut self.session
        {
            let left = change(knob, knob.lkg);
            session.note_co_tried(&left, boot.as_deref(), now);
            session.end_co_tried(now);
            session.co_tried_failed(&left);
        }
    }

    /// Records the kept value of `knob` as failed with `outcome` and owes its
    /// step back. At factory there is nothing to step back.
    pub(super) fn owe_kept_value(&mut self, knob: &KnobState, outcome: TrialOutcome) {
        if moved_away(&knob.spec, knob.factory, knob.lkg) {
            self.owe_step_back(&knob.spec.id, knob.lkg, outcome);
        }
    }

    /// Records `kept` of `knob` as failed with `outcome` and owes its step
    /// back, unless that is owed already: one owed for the same value stands
    /// for every later failure of it, or the list would grow for as long as
    /// it waits.
    pub(super) fn owe_step_back(&mut self, knob: &KnobId, kept: i32, outcome: TrialOutcome) {
        self.owe_step_back_with(knob, kept, outcome, StepBackTarget::OneStep);
    }

    /// Like [`Executor::owe_step_back`], with a chosen [`StepBackTarget`].
    /// If an owed step back for the same `(knob, kept)` already exists, its
    /// target is upgraded when `target` is stronger without recording a
    /// duplicate outcome.
    pub(super) fn owe_step_back_with(
        &mut self,
        knob: &KnobId,
        kept: i32,
        outcome: TrialOutcome,
        target: StepBackTarget,
    ) {
        let Some(session) = &mut self.session else {
            return;
        };
        if let Some(existing) = session
            .owed_step_backs
            .iter_mut()
            .find(|o| &o.knob == knob && o.kept == kept)
        {
            if target_rank(target) > target_rank(existing.target) {
                existing.target = target;
            }
            return;
        }
        self.record_trials(
            &[KnobChange {
                knob: knob.clone(),
                value: kept,
            }],
            outcome,
        );
        if let Some(session) = &mut self.session {
            session.owed_step_backs.push(OwedStepBack {
                knob: knob.clone(),
                kept,
                target,
            });
        }
    }

    /// Queues or upgrades an owed step back without recording a failure at
    /// `kept` (used when the knob was already recorded at its trial value).
    pub(super) fn queue_owed_step_back(
        &mut self,
        knob: &KnobId,
        kept: i32,
        target: StepBackTarget,
    ) {
        let Some(session) = &mut self.session else {
            return;
        };
        if let Some(existing) = session
            .owed_step_backs
            .iter_mut()
            .find(|o| &o.knob == knob && o.kept == kept)
        {
            if target_rank(target) > target_rank(existing.target) {
                existing.target = target;
            }
            return;
        }
        session.owed_step_backs.push(OwedStepBack {
            knob: knob.clone(),
            kept,
            target,
        });
    }

    /// Takes the owed step backs as far as they can go now; what stays owed
    /// is tried again in the next round. `Err` while a candidate of somebody
    /// else is on the hardware: it is not written over, and the work waits.
    pub(super) async fn settle_step_backs(&mut self) -> Result<(), Blocked> {
        let mut result = Ok(());
        let mut at = 0;
        let mut absent = 0;
        while let Some(owed) = self
            .session
            .as_ref()
            .and_then(|s| s.owed_step_backs.get(at))
            .cloned()
        {
            if self.inbox.is_pending() {
                break;
            }
            match self.settle_step_back(&owed).await {
                Settled::Done => {
                    if let Some(session) = &mut self.session {
                        session.owed_step_backs.remove(at);
                    }
                    self.save();
                }
                Settled::Owed => at += 1,
                Settled::Absent => {
                    absent += 1;
                    at += 1;
                }
                Settled::Foreign => {
                    result = Err(Blocked {
                        reason: WaitReason::CandidateActive,
                        hold: Hold::For(self.cfg.hwd_retry),
                    });
                    at += 1;
                }
            }
        }
        // The pause grows for as long as the same ones wait for their knobs.
        let owed = self.session.as_ref().map(|s| s.owed_step_backs.clone());
        let owed = owed.filter(|o| self.real_hardware && absent > 0 && o.len() == absent);
        let before = self.absent_step_backs.take();
        self.absent_step_backs = owed.map(|owed| match before {
            Some(before) if before.0 == owed => before,
            _ => (owed, self.cfg.hwd_retry),
        });
        result
    }

    /// One try at the step back `owed`.
    async fn settle_step_back(&mut self, owed: &OwedStepBack) -> Settled {
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                eprintln!("brain: cannot step back: {e}");
                return Settled::Owed;
            }
        };
        // Without the knob there is nothing to write to for now.
        let Some(knob) = knobs.iter().find(|k| k.spec.id == owed.knob) else {
            return Settled::Absent;
        };
        // A value kept since that is nearer factory than the failed one ends
        // it, and is not written over.
        let failures = self
            .store
            .failure_points()
            .ok()
            .and_then(|mut map| map.remove(&owed.knob))
            .unwrap_or_default();
        let target_value = desired_target(knob, owed.kept, owed.target, &failures);
        let needed = match owed.target {
            StepBackTarget::OneStep => still_beyond(knob, knob.lkg, owed.kept),
            StepBackTarget::Margin | StepBackTarget::Factory => {
                moved_away(&knob.spec, target_value, knob.lkg)
            }
        };
        if !needed {
            return Settled::Done;
        }
        // Stored before anything is written to the hardware.
        if !self.save() {
            return Settled::Owed;
        }
        let status = match self.hwd.status().await {
            Ok(status) => status,
            Err(e) => {
                eprintln!("brain: cannot step back: {e}");
                return Settled::Owed;
            }
        };
        // A leftover of our own is taken off before the step is applied. A
        // candidate without an identity is never ours.
        let own = self.session.as_ref().and_then(Session::owned_candidate_id);
        if status.candidate_active && (own.is_none() || status.candidate_id.as_deref() != own) {
            return Settled::Foreign;
        }
        match self
            .step_one_back(knob, owed.target, target_value, &knobs)
            .await
        {
            Ok(value) => {
                self.note_left(knob);
                // A later crash is blamed on what is kept now.
                let mut now = knobs.clone();
                now.retain(|k| k.spec.id == owed.knob);
                for k in &mut now {
                    k.lkg = value;
                }
                if let Some(session) = &mut self.session
                    && session.co_recheck
                {
                    note_kept_co(&mut session.co_recheck_kept, &now);
                }
                now.extend(knobs.iter().filter(|k| k.spec.id != owed.knob).cloned());
                self.note_seen(&now);
                Settled::Done
            }
            Err(e) => {
                eprintln!("brain: cannot step back: {e}");
                Settled::Owed
            }
        }
    }

    /// Keeps `target_value`, stepping further past factory if the daemon
    /// rejects it with `MarginTooSmall` for a `Margin` or `Factory` step back.
    async fn step_one_back(
        &mut self,
        knob: &KnobState,
        target: StepBackTarget,
        mut value: i32,
        expected: &[KnobState],
    ) -> Result<i32, HwdError> {
        let mut stepped = self.apply_and_keep(change(knob, value), expected).await;
        // The daemon keeps its own distance from values that failed on it.
        // A step inside that distance is refused; the nearest value outside
        // it is tried once, if it is within reach of one change.
        if let Err(HwdError::Api(ApiError::KnobRejected {
            rejection:
                Rejection::MarginTooSmall {
                    failed_at,
                    min_margin_steps,
                },
            ..
        })) = &stepped
            && let Some(edge) = margin_edge_for(
                knob,
                *failed_at,
                *min_margin_steps,
                target != StepBackTarget::OneStep,
            )
            && edge != value
        {
            value = edge;
            stepped = self.apply_and_keep(change(knob, value), expected).await;
        }
        stepped?;
        self.record_trials(&change(knob, value), TrialOutcome::SteppedBack);
        Ok(value)
    }

    async fn apply_and_keep(
        &mut self,
        changes: Vec<KnobChange>,
        expected: &[KnobState],
    ) -> Result<(), HwdError> {
        let unavailable = || HwdError::Unavailable("cannot save candidate state".into());
        if !self.revert_trial_candidate().await {
            return Err(HwdError::Unavailable(
                "candidate cleanup still pending".into(),
            ));
        }
        let id = self.hwd.reserve_candidate().await?;
        let session = self.session.as_mut().ok_or_else(unavailable)?;
        session.candidate_cleanup = Some(CandidateCleanup {
            id: id.clone(),
            failure_note: None,
        });
        if !self.save() {
            return Err(unavailable());
        }
        let result = match self
            .hwd
            .apply_reserved_candidate(id.clone(), changes, expected.to_vec())
            .await
        {
            Ok(()) => self.hwd.promote_owned(id).await,
            Err(error) => Err(error),
        };
        if result.is_ok() {
            if let Some(session) = &mut self.session {
                session.candidate_cleanup = None;
            }
        } else {
            self.revert_trial_candidate().await;
        }
        result
    }
}

/// What a look at the kernel log came to.
pub(super) enum Look {
    /// The log could not be read, or a command came first. Nothing is marked
    /// as seen.
    Unread,
    Clean,
    /// Errors were found and taken up.
    Errors,
}

/// What became of one try at an owed step back.
enum Settled {
    /// Taken, or nothing is left to take.
    Done,
    Owed,
    /// Its knob is not offered.
    Absent,
    /// A candidate of somebody else is on the hardware.
    Foreign,
}

pub(super) fn change(knob: &KnobState, value: i32) -> Vec<KnobChange> {
    vec![KnobChange {
        knob: knob.spec.id.clone(),
        value,
    }]
}

/// Whether keeping `value` still leaves a step back to take from `failed`:
/// it is beyond factory, and not nearer factory than `failed` was.
fn still_beyond(knob: &KnobState, value: i32, failed: i32) -> bool {
    moved_away(&knob.spec, knob.factory, value) && !moved_away(&knob.spec, value, failed)
}

fn target_rank(target: StepBackTarget) -> u8 {
    match target {
        StepBackTarget::OneStep => 0,
        StepBackTarget::Margin => 1,
        StepBackTarget::Factory => 2,
    }
}

/// Computes the target value for an owed step back. For `Margin` and
/// `Factory`, if `factory` itself is barred by a known failure point, returns
/// the nearest allowed safer value within safe bounds.
pub(super) fn desired_target(
    knob: &KnobState,
    failed: i32,
    target: StepBackTarget,
    failures: &[i32],
) -> i32 {
    let spec = &knob.spec;
    let step = i64::from(spec.step);
    let base = match target {
        StepBackTarget::OneStep => match spec.stable_direction {
            Direction::Increase => failed.saturating_add(spec.step).min(knob.factory),
            Direction::Decrease => failed.saturating_sub(spec.step).max(knob.factory),
        },
        StepBackTarget::Margin => {
            let gap = i64::from(spec.min_margin_steps).saturating_mul(step);
            let raw = match spec.stable_direction {
                Direction::Increase => {
                    (i64::from(failed).saturating_add(gap)).min(i64::from(knob.factory))
                }
                Direction::Decrease => {
                    (i64::from(failed).saturating_sub(gap)).max(i64::from(knob.factory))
                }
            };
            i32::try_from(raw).unwrap_or(knob.factory)
        }
        StepBackTarget::Factory => knob.factory,
    };
    if target == StepBackTarget::OneStep {
        return base;
    }
    nearest_safe_allowed(knob, base, failures)
}

fn nearest_safe_allowed(knob: &KnobState, base: i32, failures: &[i32]) -> i32 {
    let spec = &knob.spec;
    if aituner_schema::limits::is_cpu_limit(&spec.id) && base <= knob.factory {
        return base;
    }
    let step = i64::from(spec.step).max(1);
    let gap = i64::from(spec.min_margin_steps).saturating_mul(step);
    match spec.stable_direction {
        Direction::Increase => {
            let Some(&worst) = failures.iter().max() else {
                return base;
            };
            let min_allowed = i64::from(worst).saturating_add(gap);
            let aligned = if min_allowed > i64::from(knob.factory) {
                let off = min_allowed - i64::from(knob.factory);
                let steps = (off + step - 1) / step;
                i64::from(knob.factory) + steps * step
            } else {
                min_allowed
            };
            let target = i64::from(base).max(aligned).min(i64::from(spec.safe_max));
            i32::try_from(target).unwrap_or(spec.safe_max)
        }
        Direction::Decrease => {
            let Some(&worst) = failures.iter().min() else {
                return base;
            };
            let max_allowed = i64::from(worst).saturating_sub(gap);
            let aligned = if max_allowed < i64::from(knob.factory) {
                let off = i64::from(knob.factory) - max_allowed;
                let steps = (off + step - 1) / step;
                i64::from(knob.factory) - steps * step
            } else {
                max_allowed
            };
            let target = i64::from(base).min(aligned).max(i64::from(spec.safe_min));
            i32::try_from(target).unwrap_or(spec.safe_min)
        }
    }
}

/// The value nearest the kept one that stays `min_margin_steps` clear of a
/// failure at `failed_at` on the stable side, if one change may reach it from
/// the kept value.
#[cfg(test)]
fn margin_edge(knob: &KnobState, failed_at: i32, min_margin_steps: u32) -> Option<i32> {
    margin_edge_for(knob, failed_at, min_margin_steps, false)
}

pub(super) fn margin_edge_for(
    knob: &KnobState,
    failed_at: i32,
    min_margin_steps: u32,
    allow_past_factory: bool,
) -> Option<i32> {
    let spec = &knob.spec;
    let gap = i64::from(min_margin_steps) * i64::from(spec.step);
    let edge = match spec.stable_direction {
        Direction::Increase => i64::from(failed_at) + gap,
        Direction::Decrease => i64::from(failed_at) - gap,
    };
    let edge = match (spec.stable_direction, allow_past_factory) {
        (Direction::Increase, false) => edge.min(i64::from(knob.factory)),
        (Direction::Decrease, false) => edge.max(i64::from(knob.factory)),
        (Direction::Increase, true) => edge.min(i64::from(spec.safe_max)),
        (Direction::Decrease, true) => edge.max(i64::from(spec.safe_min)),
    };
    let edge = i32::try_from(edge).ok()?;
    let reach = i64::from(spec.max_delta_per_change);
    let reachable =
        !moved_away(spec, knob.lkg, edge) || (i64::from(edge) - i64::from(knob.lkg)).abs() <= reach;
    reachable.then_some(edge)
}

#[cfg(test)]
mod tests {
    use aituner_schema::{KnobId, KnobSpec, Unit};

    use super::*;

    #[test]
    fn margin_edge_ignores_delta_toward_stability() {
        let knob = KnobState {
            spec: KnobSpec {
                id: KnobId::try_from("cpu.co.core0").unwrap(),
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
            lkg: -30,
            current: -30,
            effective_min: -40,
            effective_max: 10,
        };
        assert_eq!(margin_edge(&knob, -28, 8), Some(-20));
        assert_eq!(margin_edge(&knob, -40, 3), None);
    }
}
