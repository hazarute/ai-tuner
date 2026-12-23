//! What a limit trial costs in speed.

use std::collections::BTreeMap;
use std::time::Duration;

use aituner_ai::{ConsultReason, NotRunReason, TrialOutcome};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::limits::moved_away;
use aituner_schema::{
    ApiError, Event, EventKind, KnobChange, KnobId, KnobState, PatternKind, Rejection,
    RevertReason, Sampling,
};

use super::monitor::{desired_target, margin_edge_for};
use super::reconcile::Reconciled;
use super::trial::{Attempt, NotApplied, first_cpu};
use super::{Executor, MachineCrashed, add_reason, limit_stop_message};
use crate::bench::{BenchRun, CancelToken, Interrupt};
use crate::hwd_client::HwdError;
use crate::store::{CandidateCleanup, ReferenceRun, SpeedReference, SpeedStop, StepBackTarget};

/// What the measuring runs sample besides the speed.
const PACKAGE_W: &str = "cpu.package_w";
const TEMP_C: &str = "cpu.temp_c";

/// The failure at factory values that stops limit trials.
const MAX_FACTORY_FAILURES: usize = 2;

/// How a measurement of the reference ended, as far as its own runs tell.
enum ReferenceEnd {
    /// The readings of the counted runs: all cores, then a single one.
    Measured(f64, f64),
    /// The user came back or a command came; what the logs say may be more.
    Cut,
    Broken(NotRunReason),
    /// The daemon takes no candidate now.
    NotApplied(NotApplied),
}

/// The factory value of every CPU knob in `knobs`.
fn cpu_factory(knobs: &[KnobState]) -> BTreeMap<KnobId, i32> {
    knobs
        .iter()
        .filter(|k| k.spec.id.as_str().starts_with("cpu."))
        .map(|k| (k.spec.id.clone(), k.factory))
        .collect()
}

/// What hardware errors make of a measurement at factory values.
fn hardware_failure(errors: &[KernelError]) -> TrialOutcome {
    match errors.iter().any(|e| e.kind == KernelErrorKind::Mce) {
        true => TrialOutcome::Mce,
        false => TrialOutcome::NvidiaXid,
    }
}

impl Executor {
    /// The runs that measure the speed, in order: a warm-up that is not
    /// counted, all cores under the heavy load, and one core under the light
    /// load.
    fn measure_runs(&self, phase_id: &str) -> Vec<BenchRun> {
        let metrics = [PACKAGE_W, TEMP_C].iter().filter_map(|m| m.parse().ok());
        let all_core = BenchRun {
            phase_id: phase_id.to_owned(),
            kind: PatternKind::CpuAllCoreHeavy,
            cpu: None,
            period_ms: None,
            duration: self.cfg.baseline,
            sampling: Duration::from_secs(Sampling::default().interval_s.into()),
            metrics: metrics.collect(),
            load: true,
        };
        let single = BenchRun {
            kind: PatternKind::CpuSingleCoreLight,
            cpu: Some(first_cpu(&self.cores, 0).unwrap_or(0)),
            ..all_core.clone()
        };
        vec![all_core.clone(), all_core, single]
    }

    /// Whether the phase of `changes` asks for nothing but watching: a limit
    /// trial of it is tested by the measuring runs alone.
    pub(super) fn phase_only_watches(&self, changes: &[KnobChange]) -> bool {
        self.phase_for(changes).is_some_and(|phase| {
            let mut asked = phase.test.patterns.iter().filter(|p| p.minutes > 0);
            asked.clone().next().is_some() && asked.all(|p| p.kind == PatternKind::Idle)
        })
    }

    /// Makes the measuring runs on the candidate of a limit trial. `false`
    /// means the trial does not go on, and that has been dealt with.
    pub(super) async fn measure_candidate(
        &mut self,
        on: Attempt<'_>,
        token: &CancelToken,
    ) -> Result<bool, MachineCrashed> {
        let phase_id = self
            .phase_for(&on.trial.changes)
            .map(|phase| phase.id.clone())
            .unwrap_or_default();
        for run in self.measure_runs(&phase_id) {
            if token.reason() == Some(Interrupt::UserReturned) {
                self.interrupt_trial(on).await;
                return Ok(false);
            }
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(false);
            }
            // The clock of its single core is not that of a tuned one.
            let mut reached = None;
            if !self
                .run_pattern(on, &run, token, &mut reached, false)
                .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a measurement of the reference has yet to be closed.
    pub(super) fn reference_is_open(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.speed.reference_run.is_some())
    }

    /// The reference to compare a trial over `knobs` with, if one is valid.
    /// One measured just now serves the attempt that follows it; a test the
    /// user asks for takes no other.
    pub(super) fn take_reference(&mut self, knobs: &[KnobState]) -> Option<SpeedReference> {
        let factory = cpu_factory(knobs);
        let duration_s = self.cfg.baseline.as_secs();
        let holds = |r: &SpeedReference| r.factory == factory && r.duration_s == duration_s;
        if let Some(measured) = self.go_reference.take().filter(holds) {
            return Some(measured);
        }
        let boot = self.bench.boot_id();
        let stored = self.session.as_ref()?.speed.reference.as_ref()?;
        let valid = !self.test_now && boot.is_some() && stored.boot == boot && holds(stored);
        valid.then(|| stored.clone())
    }

    /// Measures the speed at factory values with a candidate of the program's
    /// own, which is taken back whatever comes of it. The limit trial that is
    /// to be compared with it waits in its slot meanwhile, so that nothing
    /// that happens is taken for its doing, and is the pending one again
    /// after a good measurement. The caller holds the computer idle.
    pub(super) async fn measure_reference(
        &mut self,
        knobs: &[KnobState],
        token: &CancelToken,
    ) -> Result<(), MachineCrashed> {
        self.return_to_slot();
        self.closed_reference = None;
        let end = match self.apply_factory(knobs).await {
            Ok(()) => self.run_reference(token).await?,
            Err(end) => end,
        };
        self.close_reference(end, knobs).await;
        Ok(())
    }

    /// Puts every CPU knob to factory, as a candidate that the stored mark
    /// tells from any other.
    async fn apply_factory(&mut self, knobs: &[KnobState]) -> Result<(), ReferenceEnd> {
        let blocked = |blocked| ReferenceEnd::NotApplied(NotApplied::Blocked(blocked));
        self.cleanup_candidate().await.map_err(blocked)?;
        let failures = self.store.failure_points().map_err(|e| {
            eprintln!("brain: {e}");
            blocked(self.bench_blocked())
        })?;
        let mut changes: Vec<KnobChange> = knobs
            .iter()
            .filter(|k| k.spec.id.as_str().starts_with("cpu."))
            .map(|k| {
                let failed = failures.get(&k.spec.id).map_or(&[][..], Vec::as_slice);
                let factory = desired_target(k, k.lkg, StepBackTarget::Factory, failed);
                // Only a curve-optimizer value can be kept on the safe side.
                let keeps = k.spec.id.as_str().starts_with("cpu.co.")
                    && moved_away(&k.spec, k.lkg, factory);
                KnobChange {
                    knob: k.spec.id.clone(),
                    value: if keeps { k.lkg } else { factory },
                }
            })
            .collect();
        // The daemon keeps its own distance from values that failed on it:
        // each barred one is moved out of it once.
        let mut moved: Vec<KnobId> = Vec::new();
        loop {
            let error = match self.apply_reference(&changes, knobs).await? {
                None => return Ok(()),
                Some(error) => error,
            };
            eprintln!("brain: factory values were not applied: {error}");
            if let HwdError::Api(ApiError::KnobRejected {
                knob,
                rejection:
                    Rejection::MarginTooSmall {
                        failed_at,
                        min_margin_steps,
                    },
            }) = &error
                && !moved.contains(knob)
                && let Some(state) = knobs.iter().find(|k| &k.spec.id == knob)
                && let Some(edge) = margin_edge_for(state, *failed_at, *min_margin_steps, true)
                && let Some(change) = changes.iter_mut().find(|c| &c.knob == knob)
            {
                change.value = edge;
                moved.push(knob.clone());
                continue;
            }
            if matches!(error, HwdError::Api(ApiError::Stopped))
                && let Some(session) = &mut self.session
            {
                session.user_stopped = true;
                session.factory_reset_seen = true;
                return Err(ReferenceEnd::Cut);
            }
            return Err(match self.unusable_daemon(&error) {
                Some(waits) => ReferenceEnd::NotApplied(waits),
                None => ReferenceEnd::Broken(NotRunReason::Refused),
            });
        }
    }

    /// One try at applying `changes`. `Some` is the error of the daemon.
    async fn apply_reference(
        &mut self,
        changes: &[KnobChange],
        knobs: &[KnobState],
    ) -> Result<Option<HwdError>, ReferenceEnd> {
        let blocked = |blocked| ReferenceEnd::NotApplied(NotApplied::Blocked(blocked));
        let id = match self.hwd.reserve_candidate().await {
            Ok(id) => id,
            Err(e) => return Err(blocked(self.hwd_blocked(&e))),
        };
        let run = ReferenceRun {
            candidate_id: id.clone(),
            applied_ms: self.clock.now_unix_ms(),
            applied_boot: self.bench.boot_id(),
            failed: false,
            over: false,
            slept: false,
            unread: false,
        };
        if let Some(session) = &mut self.session {
            session.limit_attempt_after = None;
            session.candidate_cleanup = Some(CandidateCleanup {
                id: id.clone(),
                failure_note: None,
            });
            session.speed.reference_run = Some(run);
        }
        // The mark is stored before anything reaches the hardware.
        if !self.save() {
            if let Some(session) = &mut self.session {
                session.candidate_cleanup = None;
                session.speed.reference_run = None;
            }
            return Err(blocked(self.bench_blocked()));
        }
        if self.inbox.is_pending() {
            return Err(ReferenceEnd::Cut);
        }
        let applied = self
            .hwd
            .apply_reserved_candidate(id, changes.to_vec(), knobs.to_vec())
            .await;
        Ok(applied.err())
    }

    /// The measuring runs at factory values. Their windows are not kept: the
    /// model would take them for runs of a trial.
    async fn run_reference(&mut self, token: &CancelToken) -> Result<ReferenceEnd, MachineCrashed> {
        let mut readings = Vec::new();
        for run in self.measure_runs("") {
            if token.reason() == Some(Interrupt::UserReturned) || self.inbox.is_pending() {
                return Ok(ReferenceEnd::Cut);
            }
            let seen = match self.watched_run(&run, token, &[], false).await {
                Ok(seen) => seen,
                Err(e) => {
                    eprintln!("brain: test run failed: {e}");
                    return Ok(ReferenceEnd::Broken(NotRunReason::LoadFailed));
                }
            };
            // The mark is in the session: the daemon's event of the crash is
            // told by it at the next boot.
            if seen.interrupted == Some(Interrupt::Crashed) {
                return Err(MachineCrashed);
            }
            if seen.mismatches > 0 || !seen.kernel_errors.is_empty() {
                let outcome = match seen.mismatches {
                    0 => hardware_failure(&seen.kernel_errors),
                    _ => TrialOutcome::ComputeMismatch,
                };
                self.note_factory_failure(outcome, ConsultReason::ErrorEvent);
                return Ok(ReferenceEnd::Cut);
            }
            if seen.interrupted == Some(Interrupt::UserReturned) || self.inbox.stop_requested() {
                return Ok(ReferenceEnd::Cut);
            }
            // What the events say of it is seen as the measurement is closed.
            let ours = match (self.hwd.status().await, &self.session) {
                (Ok(status), Some(session)) => {
                    let run = session.speed.reference_run.as_ref();
                    status.candidate_active
                        && status.candidate_id.as_ref() == run.map(|run| &run.candidate_id)
                }
                (Ok(_), None) => false,
                (Err(e), _) => {
                    let blocked = NotApplied::Blocked(self.hwd_blocked(&e));
                    return Ok(ReferenceEnd::NotApplied(blocked));
                }
            };
            if !ours || seen.interrupted.is_some() {
                return Ok(ReferenceEnd::Broken(NotRunReason::TakenBack));
            }
            readings.push(seen.window.iterations_per_s);
        }
        Ok(match readings[..] {
            [_, all_core, single_core] => ReferenceEnd::Measured(all_core, single_core),
            _ => ReferenceEnd::Broken(NotRunReason::LoadFailed),
        })
    }

    /// Takes the reference off the hardware and makes of the measurement what
    /// its runs and the logs say. Where the daemon cannot be asked the mark
    /// stays, and the next reconciliation closes it.
    async fn close_reference(&mut self, end: ReferenceEnd, knobs: &[KnobState]) {
        // A stop that is waiting must be stored before the daemon is asked.
        let stopping = self.inbox.stop_queued();
        if let Some(session) = &mut self.session {
            session.user_stopped |= stopping;
        }
        if self.reference_is_open()
            && let Reconciled::Blocked(blocked) = self.reconcile().await
        {
            return self.wait(blocked).await;
        }
        let closed = self.closed_reference.take();
        let failed = closed.as_ref().is_some_and(|run| run.failed);
        let stopped = self.session.as_ref().is_none_or(|s| s.user_stopped);
        if failed || stopped {
            return;
        }
        let end = match end {
            ReferenceEnd::Measured(..) if closed.as_ref().is_none_or(|run| run.unread) => {
                ReferenceEnd::Broken(NotRunReason::LogUnreadable)
            }
            // The computer slept: nobody is asked about that.
            ReferenceEnd::Broken(_) if closed.is_some_and(|run| run.slept) => ReferenceEnd::Cut,
            end => end,
        };
        match end {
            ReferenceEnd::Measured(all_core, single_core) => {
                let measured = SpeedReference {
                    boot: self.bench.boot_id(),
                    factory: cpu_factory(knobs),
                    duration_s: self.cfg.baseline.as_secs(),
                    all_core,
                    single_core,
                };
                self.take_out_of_slot();
                // With the user at the computer it is good for this test only.
                if !self.test_now
                    && let Some(session) = &mut self.session
                {
                    session.speed.reference = Some(measured.clone());
                }
                self.go_reference = Some(measured);
            }
            // The next try does not follow at once: nothing counts these.
            ReferenceEnd::Cut => self.slot_backoff = true,
            ReferenceEnd::NotApplied(waits) => self.wait_to_apply(waits).await,
            ReferenceEnd::Broken(why) => {
                self.take_out_of_slot();
                if self.running_limit_trial() {
                    self.break_trial(ConsultReason::ErrorEvent, why);
                }
            }
        }
    }

    /// Reads the log of hardware errors for a measurement of the reference
    /// that is over. What it says is not blamed on the kept values, which
    /// were not on then.
    pub(super) async fn look_behind_reference(&mut self) {
        let Some(run) = self
            .session
            .as_ref()
            .and_then(|s| s.speed.reference_run.clone())
        else {
            return;
        };
        // The log only has this boot's errors, and the reference was not on
        // in it.
        if let (Some(then), Some(now)) = (&run.applied_boot, &self.bench.boot_id())
            && then != now
        {
            return;
        }
        let began = self.clock.now_unix_ms();
        let errors = match self.bench.errors_since(run.applied_ms).await {
            Ok(errors) => errors,
            Err(e) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                if let Some(session) = &mut self.session
                    && let Some(run) = &mut session.speed.reference_run
                {
                    run.unread = true;
                }
                Vec::new()
            }
        };
        if !errors.is_empty() {
            self.note_factory_failure(hardware_failure(&errors), ConsultReason::ErrorEvent);
        }
        self.checked_log(began, &errors);
    }

    /// Takes up `event` of the daemon where it is about a reference that has
    /// yet to be closed. `true` where that is all there is to it: the
    /// candidate was no trial, and the model is not to take it for one.
    pub(super) fn take_reference_event(&mut self, event: &Event) -> bool {
        let Some(run) = self
            .session
            .as_mut()
            .and_then(|s| s.speed.reference_run.as_mut())
            .filter(|run| !run.over)
        else {
            return false;
        };
        match &event.kind {
            EventKind::CandidateCrashed { .. }
                if event
                    .candidate_id
                    .as_ref()
                    .is_none_or(|id| *id == run.candidate_id) =>
            {
                run.over = true;
                self.note_factory_failure(TrialOutcome::Crashed, ConsultReason::Crash);
                true
            }
            EventKind::CandidateApplied { .. } => true,
            EventKind::CandidateReverted { reason } => {
                run.over = true;
                run.slept = *reason == RevertReason::Sleep;
                true
            }
            EventKind::CandidateDiscardedOnShutdown => {
                run.over = true;
                true
            }
            // A write that did not take: the attempt counts as a broken one,
            // and that says when the model is told.
            EventKind::ReadbackMismatch { .. } => true,
            // The event itself is told like any other.
            EventKind::ThermalTrip { .. } => {
                self.note_factory_failure(TrialOutcome::Thermal, ConsultReason::Thermal);
                false
            }
            _ => false,
        }
    }

    /// The computer failed at factory values, once for each measurement. It
    /// is no failure of any value and nothing is recorded; the waiting trial
    /// says why it was not run. The second one stops limit trials.
    fn note_factory_failure(&mut self, outcome: TrialOutcome, reason: ConsultReason) {
        let Some(session) = &mut self.session else {
            return;
        };
        let speed = &mut session.speed;
        match &mut speed.reference_run {
            Some(run) if !run.failed => run.failed = true,
            _ => return,
        }
        speed.reference = None;
        speed.factory_failures.push(outcome);
        add_reason(&mut session.pending_reasons, reason);
        if let Some(trial) = &mut session.load_trial {
            trial.not_run.why = Some(NotRunReason::FailedAtFactory);
        }
        if speed.factory_failures.len() >= MAX_FACTORY_FAILURES {
            let crashes = speed.factory_failures.iter();
            let stop = match crashes.clone().all(|f| *f == TrialOutcome::Crashed) {
                true => SpeedStop::FactoryCrash,
                false => SpeedStop::FactoryFailure,
            };
            speed.stop = Some(stop);
            session.limit_trials_stopped = true;
            self.last_explain = Some(limit_stop_message(self.cfg.lang, Some(stop)).to_owned());
        }
        self.slot_backoff = true;
        self.test_now = false;
    }
}
