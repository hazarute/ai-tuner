//! Keeping an eye on the computer once every phase is done: looking for
//! hardware errors and stepping a core back that raised one. None of it needs
//! a model, and it goes on while the model cannot be asked.

use std::collections::BTreeSet;

use aituner_ai::{ConsultReason, TrialOutcome};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::limits::moved_away;
use aituner_schema::{ApiError, Direction, KnobChange, KnobState, Rejection, Stage};

use crate::hwd_client::HwdError;
use crate::store::CandidateCleanup;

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
                Ok(events) => self.take_events(&events).await,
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
        self.checked_log(started, &errors);
        if errors.is_empty() {
            return;
        }
        if let Some(session) = &mut self.session {
            // A trial still waiting is not applied over an error before the
            // model has heard of it.
            session.take_trial();
            add_reason(&mut session.pending_reasons, ConsultReason::Monitoring);
        }
        // Stored first: a brain that ends after a step back must not find the
        // same error and step back again.
        if self.save() {
            self.step_back(&errors).await;
        }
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
        for n in cores {
            let knobs = match self.hwd.knobs().await {
                Ok(knobs) => knobs,
                Err(e) => {
                    eprintln!("brain: cannot step back: {e}");
                    return;
                }
            };
            let name = format!("cpu.co.core{n}");
            let initial = knobs.iter().find(|k| k.spec.id.as_str() == name);
            if let Some(initial) = initial
                && moved_away(&initial.spec, initial.factory, initial.lkg)
            {
                // Never replace a candidate belonging to another actor.
                if !matches!(self.hwd.status().await, Ok(status) if !status.candidate_active) {
                    return;
                }
                let knobs = match self.hwd.knobs().await {
                    Ok(knobs) => knobs,
                    Err(e) => {
                        eprintln!("brain: cannot step back: {e}");
                        return;
                    }
                };
                if let Some(knob) = knobs.iter().find(|k| k.spec.id.as_str() == name)
                    && (knob.factory, knob.lkg) == (initial.factory, initial.lkg)
                    && moved_away(&knob.spec, knob.factory, knob.lkg)
                {
                    self.step_one_back(knob, &knobs).await;
                }
            }
        }
    }

    /// Records the kept value of `knob` as failed and keeps the one a step
    /// nearer factory instead.
    async fn step_one_back(&mut self, knob: &KnobState, expected: &[KnobState]) {
        let change = |value| {
            vec![KnobChange {
                knob: knob.spec.id.clone(),
                value,
            }]
        };
        self.record_trials(&change(knob.lkg), TrialOutcome::Mce);
        let spec = &knob.spec;
        let value = match spec.stable_direction {
            Direction::Increase => knob.lkg.saturating_add(spec.step).min(knob.factory),
            Direction::Decrease => knob.lkg.saturating_sub(spec.step).max(knob.factory),
        };
        let mut stepped = self.apply_and_keep(change(value), expected).await;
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
            && let Some(edge) = margin_edge(knob, *failed_at, *min_margin_steps)
            && edge != value
        {
            stepped = self.apply_and_keep(change(edge), expected).await;
            if stepped.is_ok() {
                return self.record_trials(&change(edge), TrialOutcome::SteppedBack);
            }
        }
        match stepped {
            Ok(()) => self.record_trials(&change(value), TrialOutcome::SteppedBack),
            Err(HwdError::Api(ApiError::StateChanged)) => {
                eprintln!("brain: cannot step back: hardware state changed");
            }
            Err(e) => {
                eprintln!("brain: cannot step back: {e}");
            }
        }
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

/// The value nearest the kept one that stays `min_margin_steps` clear of a
/// failure at `failed_at` on the stable side, if it is no further than factory
/// and one change may reach it from the kept value.
fn margin_edge(knob: &KnobState, failed_at: i32, min_margin_steps: u32) -> Option<i32> {
    let spec = &knob.spec;
    let gap = i64::from(min_margin_steps) * i64::from(spec.step);
    let edge = match spec.stable_direction {
        Direction::Increase => i64::from(failed_at) + gap,
        Direction::Decrease => i64::from(failed_at) - gap,
    };
    let edge = match spec.stable_direction {
        Direction::Increase => edge.min(i64::from(knob.factory)),
        Direction::Decrease => edge.max(i64::from(knob.factory)),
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
                above_factory_requires_push_limits: false,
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
