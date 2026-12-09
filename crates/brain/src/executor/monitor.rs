//! Keeping an eye on the computer once every phase is done: looking for
//! hardware errors and stepping a core back that raised one. None of it needs
//! a model, and it goes on while the model cannot be asked.

use std::collections::BTreeSet;

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::limits::moved_away;
use aituner_schema::{Direction, KnobChange, KnobState, Stage};

use super::model::{Blocked, Hold};
use super::{Executor, add_reason};

impl Executor {
    /// Whether every phase of the plan has been gone through.
    pub(super) fn is_monitoring(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_monitoring())
    }

    /// One round of monitoring with nothing else to do: waits, looks and
    /// notes when the time the model asked for has come.
    pub(super) async fn monitor(&mut self) {
        self.publish(Stage::Monitoring, None);
        let interval = self.cfg.monitor_interval;
        let wait = self
            .until_consult()
            .map_or(interval, |left| left.min(interval));
        self.sleep(wait).await;
        if self.inbox.is_pending() {
            return;
        }
        self.monitor_check().await;
        if self.consult_due()
            && let Some(session) = &mut self.session
            && session.pending_reasons.is_empty()
        {
            session.pending_reasons.push(ConsultReason::Scheduled);
        }
    }

    /// Waits because of `blocked`. While monitoring the wait is a round of
    /// monitoring, so that the checks go on.
    pub(super) async fn hold_back(&mut self, blocked: Blocked) {
        if !self.is_monitoring() {
            return self.wait(blocked).await;
        }
        self.publish(Stage::Waiting, Some(blocked.reason));
        let interval = self.cfg.monitor_interval;
        self.sleep(match blocked.hold {
            Hold::For(delay) => delay.min(interval),
            Hold::UntilCommand => interval,
        })
        .await;
        if !self.inbox.is_pending() {
            self.monitor_check().await;
        }
    }

    /// Reads what the daemon and the kernel logged since the last look.
    pub(super) async fn monitor_check(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        let since = session.last_check_ms;
        if let Some(seq) = session.last_event_seq {
            match self.hwd.events_since(seq).await {
                Ok(events) => events.iter().for_each(|event| self.take_event(event)),
                // They stay in the log for the next look.
                Err(e) => eprintln!("brain: {e}"),
            }
            // Trials recorded for them must not be recorded again.
            self.save();
        }
        let started = self.clock.now_unix_ms();
        let read = self.bench.errors_since(since);
        let errors = match self.inbox.unless_command(read).await {
            None => return,
            Some(Ok(errors)) => errors,
            Some(Err(e)) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                return;
            }
        };
        // Nothing found here may be found again, or a core would be stepped
        // back twice for one error.
        let newest = errors.iter().map(|e| e.at_unix_ms).max().unwrap_or(0);
        if let Some(session) = &mut self.session {
            session.last_check_ms = newest.max(started).saturating_add(1);
        }
        if errors.is_empty() {
            return;
        }
        self.step_back(&errors).await;
        if let Some(session) = &mut self.session {
            // A trial still waiting is not applied over an error before the
            // model has heard of it.
            session.trial = None;
            add_reason(&mut session.pending_reasons, ConsultReason::Monitoring);
        }
        self.save();
    }

    /// Takes every core that raised a machine check, and whose kept value is
    /// beyond factory, one step back. Once per core, however many lines the
    /// log has about it.
    pub(super) async fn step_back(&mut self, errors: &[KernelError]) {
        // Core `n` is the one of the `n`th curve-optimizer knob, which holds
        // for the simulated hardware.
        let cores: BTreeSet<usize> = errors
            .iter()
            .filter(|e| matches!(e.kind, KernelErrorKind::Mce))
            .filter_map(|e| e.cpu)
            .filter_map(|cpu| {
                self.cores
                    .iter()
                    .position(|c| c.logical_cpus.contains(&cpu))
            })
            .collect();
        if cores.is_empty() {
            return;
        }
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                eprintln!("brain: cannot step back: {e}");
                return;
            }
        };
        for n in cores {
            let name = format!("cpu.co.core{n}");
            let knob = knobs.iter().find(|k| k.spec.id.as_str() == name);
            if let Some(knob) = knob
                && moved_away(&knob.spec, knob.factory, knob.lkg)
            {
                self.step_one_back(knob).await;
            }
        }
    }

    /// Records the kept value of `knob` as failed and keeps the one a step
    /// nearer factory instead.
    async fn step_one_back(&mut self, knob: &KnobState) {
        let change = |value| {
            vec![KnobChange {
                knob: knob.spec.id.clone(),
                value,
            }]
        };
        self.record_trials(&change(knob.lkg), TrialOutcome::Mce);
        let step = knob.spec.step;
        let value = match knob.spec.stable_direction {
            Direction::Increase => knob.lkg.saturating_add(step).min(knob.factory),
            Direction::Decrease => knob.lkg.saturating_sub(step).max(knob.factory),
        };
        // Whatever else is on the hardware would be kept along with the step.
        if !self.revert_candidate().await {
            return;
        }
        let stepped = match self.hwd.apply_candidate(change(value)).await {
            Ok(()) => self.hwd.promote().await,
            Err(e) => Err(e),
        };
        match stepped {
            Ok(()) => self.record_trials(&change(value), TrialOutcome::SteppedBack),
            Err(e) => {
                eprintln!("brain: cannot step back: {e}");
                self.revert_candidate().await;
            }
        }
    }
}
