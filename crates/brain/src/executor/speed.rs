//! What a limit trial costs in speed.

use std::collections::BTreeMap;
use std::time::Duration;

use aituner_ai::{
    ConsultReason, Lang, Measured, NotRunReason, RejectReason, Rejected, SLOWDOWN_ALLOWANCE_PCT,
    TrialOutcome, WindowSummary, accepted_slowdown, measured_factory,
};
use aituner_platform::{KernelError, KernelErrorKind};
use aituner_schema::limits::moved_away;
use aituner_schema::{
    ApiError, Event, EventKind, KnobChange, KnobId, KnobState, PatternKind, Rejection,
    RevertReason, Sampling,
};

use super::consult::count_rejected;
use super::deaths::{Ended, LoadOf};
use super::model::Blocked;
use super::monitor::{desired_target, margin_edge_for};
use super::progress::Needs;
use super::reconcile::Reconciled;
use super::trial::{Attempt, NotApplied, first_cpu};
use super::{Executor, MachineCrashed, add_reason, is_ceiling};
use crate::bench::{BenchRun, CancelToken, Interrupt};
use crate::hwd_client::HwdError;
use crate::store::{
    AllCoreReading, CHECK_INTERVAL_MS, CandidateCleanup, HalfReference, PendingTrial, ReferenceRun,
    SpeedReference, SpeedStop, StepBackTarget, TrialReadings,
};

/// What the measuring runs sample besides the speed.
pub(super) const PACKAGE_W: &str = "cpu.package_w";
pub(super) const TEMP_C: &str = "cpu.temp_c";

/// The failure at factory values that stops limit trials.
const MAX_FACTORY_FAILURES: usize = 2;

/// Measurements in a row without a verdict that end a trial.
const MAX_UNCLEAR: u32 = 3;

/// The trial that ends like that and stops limit trials.
const MAX_UNMEASURED_TRIALS: u32 = 2;

/// Two speeds that differ by less than this part of them are the same.
const SAME_SPEED: f64 = 1e-9;

/// What the counted runs did: with all cores, then with a single one.
pub(super) type Speeds = [f64; 2];

/// What the readings under a trial say against the reference. One run can be
/// too fast and the other too slow.
#[derive(Debug, PartialEq, Eq)]
struct Pace {
    /// In a run faster than factory by more than the allowance.
    too_fast: bool,
    /// In a run slower than is accepted.
    too_slow: bool,
}

/// Compares the readings unrounded, each with that of the same run. `None`
/// where a reading shows no work, or is no number.
fn pace(reference: Speeds, trial: Speeds, accepted_pct: u32) -> Option<Pace> {
    if !is_reading(reference) || !is_reading(trial) {
        return None;
    }
    let fastest = 100.0 + f64::from(SLOWDOWN_ALLOWANCE_PCT);
    let mut pairs = reference.into_iter().zip(trial);
    Some(Pace {
        too_fast: pairs.any(|(whole, speed)| speed > whole * fastest / 100.0 * (1.0 + SAME_SPEED)),
        too_slow: loses_more(reference, trial, f64::from(accepted_pct)),
    })
}

/// Whether one of the two runs lost more than `pct` percent.
fn loses_more(reference: Speeds, trial: Speeds, pct: f64) -> bool {
    let mut pairs = reference.into_iter().zip(trial);
    pairs.any(|(whole, speed)| speed < whole * (100.0 - pct) / 100.0 * (1.0 - SAME_SPEED))
}

fn is_reading(speeds: Speeds) -> bool {
    speeds.into_iter().all(shows_work)
}

pub(super) fn shows_work(speed: f64) -> bool {
    speed.is_finite() && speed > 0.0
}

/// What a measuring run is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    /// Brings the CPU to the temperature it is measured at.
    WarmUp,
    AllCore,
    SingleCore,
}

/// The counted run on every core, as `window` shows it.
fn all_core_reading(window: &WindowSummary) -> AllCoreReading {
    let shown = |metric: &str| {
        let mut seen = window.metrics.iter();
        seen.find(|m| m.metric.as_str() == metric)
    };
    let whole = |value: f64| value.is_finite().then(|| value.round() as i32);
    AllCoreReading {
        iterations_per_s: window.iterations_per_s,
        package_w: shown(PACKAGE_W).and_then(|m| whole(m.avg)),
        max_temp_c: shown(TEMP_C).and_then(|m| whole(m.max)),
    }
}

/// The larger of the two losses in whole percent, negative if faster. It is
/// rounded up, so that it is above what is accepted, a whole number too, just
/// where the loss itself is.
fn slowdown_pct(reference: Speeds, trial: Speeds) -> i32 {
    let pairs = reference.into_iter().zip(trial);
    let losses = pairs.map(|(whole, speed)| (whole - speed) / whole * 100.0);
    let up = losses.fold(f64::NEG_INFINITY, f64::max).ceil();
    // A hair above a whole number is that number, as for the verdict.
    let within = !loses_more(reference, trial, up - 1.0);
    (if within { up - 1.0 } else { up }) as i32
}

/// How a measurement of the reference ended, as far as its own runs tell.
pub(super) enum ReferenceEnd {
    Measured(Speeds),
    /// A command came; what the logs say may be more.
    Cut,
    /// The user came back.
    Returned,
    Broken(NotRunReason),
    /// The daemon takes no candidate now.
    NotApplied(NotApplied),
}

/// The value that each cooling knob in `knobs` has during the reference: one
/// kept slower than factory is put to factory, as it may be too slow for the
/// CPU at its factory power. A faster one stays on, so that the reference
/// never makes a fan slower: no such change can be refused as too large, and
/// a crash leaves no fan value that counts as failed.
fn reference_cooling(knobs: &[KnobState]) -> BTreeMap<KnobId, i32> {
    let cooling = knobs.iter().filter(|k| k.spec.factory_on_overheat);
    cooling
        .map(|k| {
            let slower = moved_away(&k.spec, k.factory, k.lkg);
            (k.spec.id.clone(), if slower { k.factory } else { k.lkg })
        })
        .collect()
}

/// When the candidate of a reference was on the hardware.
#[derive(Debug, PartialEq, Eq)]
enum TimeOn {
    Never,
    /// From its apply until then.
    Until(u64),
    /// It was on, and since when it is not cannot be told.
    Unknown,
}

/// What the `events` of a daemon whose newest is `newest_seq` tell at `now`
/// about the time `run` was on the hardware.
fn time_on(run: &ReferenceRun, events: &[Event], newest_seq: u64, now: u64) -> TimeOn {
    // The daemon lost its log and counts from the beginning again.
    if newest_seq < run.after_seq {
        return TimeOn::Unknown;
    }
    let mut on = TimeOn::Never;
    for event in events.iter().filter(|e| e.seq > run.after_seq) {
        match event.kind {
            EventKind::CandidateApplied { .. } => on = TimeOn::Unknown,
            // A time before the apply or after now is that of a clock that
            // was set.
            EventKind::CandidateReverted { .. } | EventKind::CandidatePromoted { .. } => {
                let sound = (run.applied_ms..=now).contains(&event.at_unix_ms);
                return match sound {
                    true => TimeOn::Until(event.at_unix_ms),
                    false => TimeOn::Unknown,
                };
            }
            // Told by the next start of the daemon, not as it went off.
            EventKind::CandidateDiscardedOnShutdown => return TimeOn::Unknown,
            _ => {}
        }
    }
    on
}

/// What hardware errors make of a measurement at factory values.
fn hardware_failure(errors: &[KernelError]) -> TrialOutcome {
    match errors.iter().any(|e| e.kind == KernelErrorKind::Mce) {
        true => TrialOutcome::Mce,
        false => TrialOutcome::NvidiaXid,
    }
}

/// The values on the hardware during the trial, each with its knob.
fn in_effect(on: Attempt<'_>) -> impl Iterator<Item = (&KnobState, i32)> {
    on.knobs.iter().map(move |k| {
        let tried = on.trial.changes.iter().find(|c| c.knob == k.spec.id);
        (k, tried.map_or(k.lkg, |c| c.value))
    })
}

pub(super) fn is_co(id: &KnobId) -> bool {
    id.as_str().starts_with("cpu.co.")
}

/// Whether nothing on the hardware could make the CPU faster than in the
/// reference, which ran with `cooling`: no limit is above factory, a boost
/// value included, no curve-optimizer value below it, and nothing cools more
/// than it did then.
fn nothing_speeds_up(on: Attempt<'_>, cooling: &BTreeMap<KnobId, i32>) -> bool {
    in_effect(on).all(|(k, value)| match &k.spec.id {
        id if is_ceiling(id) => value <= k.factory,
        id if is_co(id) => value >= k.factory,
        id => cooling
            .get(id)
            .is_none_or(|then| !moved_away(&k.spec, value, *then)),
    })
}

/// Whether each limit of the trial moves from what is kept toward factory, and
/// not past it.
fn only_toward_factory(on: Attempt<'_>) -> bool {
    let limits = on.trial.changes.iter().filter(|c| is_ceiling(&c.knob));
    limits.into_iter().all(|c| {
        let state = on.knobs.iter().find(|k| k.spec.id == c.knob);
        state.is_some_and(|k| (k.lkg.min(k.factory)..=k.lkg.max(k.factory)).contains(&c.value))
    })
}

/// What was measured, and under what; `all_core` is the counted run on every
/// core.
fn measured(
    on: Attempt<'_>,
    slowdown_pct: i32,
    accepted_pct: u32,
    all_core: AllCoreReading,
) -> Measured {
    let values = |wanted: fn(&KnobId) -> bool| {
        in_effect(on)
            .filter(|(k, _)| wanted(&k.spec.id))
            .map(|(k, value)| (k.spec.id.clone(), value))
            .collect()
    };
    Measured {
        slowdown_pct,
        accepted_pct,
        limits: values(is_ceiling),
        co: values(is_co),
        factory: measured_factory(on.knobs),
        package_w: all_core.package_w,
        max_temp_c: all_core.max_temp_c,
    }
}

impl Executor {
    /// The runs that measure the speed, in order: a warm-up that is not
    /// counted, all cores under the heavy load, and one core under the light
    /// load. A counted one that was `made` in an earlier pause is left out;
    /// the warm-up goes before whatever is still to be counted. The single one
    /// is `core`.
    pub(super) fn measure_runs(
        &self,
        phase_id: &str,
        made: [bool; 2],
        core: u32,
    ) -> Vec<(Part, BenchRun)> {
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
            cpu: Some(first_cpu(&self.cores, core).unwrap_or(0)),
            ..all_core.clone()
        };
        let [all_core_made, single_made] = made;
        let runs = [
            (Part::WarmUp, all_core.clone(), all_core_made && single_made),
            (Part::AllCore, all_core, all_core_made),
            (Part::SingleCore, single, single_made),
        ];
        let left = runs.into_iter().filter(|(_, _, made)| !made);
        left.map(|(part, run, _)| (part, run)).collect()
    }

    /// Whether the phase of `changes` asks for nothing but watching: a limit
    /// trial of it is tested by the measuring runs alone.
    pub(super) fn phase_only_watches(&self, changes: &[KnobChange]) -> bool {
        self.phase_for(changes).is_some_and(|phase| {
            let mut asked = phase.test.patterns.iter().filter(|p| p.minutes > 0);
            asked.clone().next().is_some() && asked.all(|p| p.kind == PatternKind::Idle)
        })
    }

    /// Makes the measuring runs on the candidate of a limit trial, as far as
    /// an earlier pause did not make them for the same `reference`, and
    /// compares them with it. `None` means the trial does not go on, and that
    /// has been dealt with.
    pub(super) async fn measure_candidate(
        &mut self,
        trial: &mut PendingTrial,
        knobs: &[KnobState],
        applied_ms: u64,
        token: &CancelToken,
        reference: &SpeedReference,
    ) -> Result<Option<Measured>, MachineCrashed> {
        let needs = self.measuring_needs();
        // What still counts stays with the trial: a warm-up may be all that
        // this pause has room for.
        let progress = &mut trial.progress;
        progress.readings = progress
            .readings
            .take()
            .filter(|known| known.reference == *reference);
        let mut readings = progress.readings.clone().unwrap_or_else(|| TrialReadings {
            reference: reference.clone(),
            all_core: None,
            single_core: None,
        });
        let phase_id = self
            .phase_for(&trial.changes)
            .map(|phase| phase.id.clone())
            .unwrap_or_default();
        let made = [readings.all_core.is_some(), readings.single_core.is_some()];
        for (part, run) in self.measure_runs(&phase_id, made, 0) {
            let on = Attempt {
                trial,
                knobs,
                applied_ms,
                needs,
            };
            if token.reason() == Some(Interrupt::UserReturned) {
                self.interrupt_trial(on).await;
                return Ok(None);
            }
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(None);
            }
            let Some(window) = self.run_on_candidate(on, &run, token, false).await? else {
                return Ok(None);
            };
            match part {
                Part::WarmUp => continue,
                Part::AllCore => readings.all_core = Some(all_core_reading(&window)),
                Part::SingleCore => readings.single_core = Some(window.iterations_per_s),
            }
            // One that shows no work is no verdict, and not worth keeping.
            let sound = readings
                .all_core
                .is_none_or(|r| shows_work(r.iterations_per_s))
                && readings.single_core.is_none_or(shows_work);
            trial.progress.readings = sound.then(|| readings.clone());
            self.store_progress(trial);
            self.note_run_kept(trial.progress.readings.is_some());
        }
        let on = Attempt {
            trial,
            knobs,
            applied_ms,
            needs,
        };
        // An error that is in the log says more than the speed.
        if !self.clear_of_errors(on).await {
            return Ok(None);
        }
        if self.inbox.is_pending() {
            self.give_way(on).await;
            return Ok(None);
        }
        let (Some(all_core), Some(single_core)) = (readings.all_core, readings.single_core) else {
            self.end_unclear(on).await;
            return Ok(None);
        };
        let whole = [reference.all_core, reference.single_core];
        let speeds = [all_core.iterations_per_s, single_core];
        let accepted_pct = self.accepted_pct(trial);
        let pace = pace(whole, speeds, accepted_pct);
        let Some(pace) =
            pace.filter(|pace| !(pace.too_fast && nothing_speeds_up(on, &reference.cooling)))
        else {
            self.end_unclear(on).await;
            return Ok(None);
        };
        if let Some(session) = &mut self.session {
            session.speed.unclear = 0;
        }
        let measured = measured(on, slowdown_pct(whole, speeds), accepted_pct, all_core);
        if pace.too_slow && !only_toward_factory(on) {
            self.end_too_slow(on.trial, &measured);
            self.revert_trial_candidate().await;
            return Ok(None);
        }
        trial.progress.measured = Some(measured.clone());
        self.store_progress(trial);
        Ok(Some(measured))
    }

    /// A measuring run counts only behind a warm-up.
    fn measuring_needs(&self) -> Needs {
        Needs {
            time: self.cfg.baseline * 2,
            own: true,
        }
    }

    /// The loss of speed that is accepted for `trial` now.
    pub(super) fn accepted_pct(&self, trial: &PendingTrial) -> u32 {
        self.session.as_ref().map_or(SLOWDOWN_ALLOWANCE_PCT, |s| {
            accepted_slowdown(s.goal, trial.max_slowdown_pct)
        })
    }

    /// Takes the candidate off after a measurement that is no verdict.
    async fn end_unclear(&mut self, on: Attempt<'_>) {
        // Its runs are made again, or the same readings would come back.
        if let Some(trial) = self.session.as_mut().and_then(|s| s.trial.as_mut()) {
            trial.progress.readings = None;
        }
        self.note_verdict(on.trial.candidate_id.as_deref());
        self.count_unclear();
        self.revert_trial_candidate().await;
    }

    /// The speed of the pending limit trial, or of the reference made for it,
    /// was measured and is no verdict. Both are measured again; after a few in
    /// a row the trial ends untested, and the second one that ends like that
    /// stops limit trials.
    fn count_unclear(&mut self) {
        self.go_reference = None;
        let Some(session) = &mut self.session else {
            return;
        };
        let speed = &mut session.speed;
        speed.reference = None;
        speed.half_reference = None;
        speed.unclear = speed.unclear.saturating_add(1);
        if speed.unclear < MAX_UNCLEAR {
            self.return_to_slot();
            self.hold_slot_back();
            return;
        }
        speed.unclear = 0;
        speed.unmeasured_trials = speed.unmeasured_trials.saturating_add(1);
        speed.tell_unmeasured = true;
        if speed.unmeasured_trials >= MAX_UNMEASURED_TRIALS {
            self.stop_limit_trials(Some(SpeedStop::Unmeasured));
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(trial) = session.take_trial() else {
            return;
        };
        let limits = trial.changes.iter().filter(|c| is_ceiling(&c.knob));
        let told = limits.map(|c| Rejected::Action {
            knob: c.knob.clone(),
            value: c.value,
            reason: RejectReason::SpeedNotMeasured,
        });
        session.pending_rejections.extend(told);
        count_rejected(session);
        self.record_trials(&trial.changes, TrialOutcome::Untested);
        self.test_now = false;
    }

    /// What the status says of a limit trial that ended because its speed
    /// could not be measured, until another one waits.
    pub(super) fn unmeasured_note(&self) -> Option<String> {
        let session = self.session.as_ref()?;
        let tells =
            session.speed.tell_unmeasured && !session.limit_trials_stopped && !session.user_stopped;
        let text = match self.cfg.lang {
            Lang::Tr => {
                "Bir sınır denemesi sonuçsuz bitti: hız üç kez ölçülemedi. Ayar kalıcı yapılmadı; modele bildirilir, sizin bir şey yapmanız gerekmez."
            }
            Lang::En => {
                "A limit trial ended without a verdict: its speed could not be measured three times in a row. The setting was not kept, and the model is told; you need not do anything."
            }
        };
        tells.then(|| text.to_owned())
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
        let (factory, cooling) = (measured_factory(knobs), reference_cooling(knobs));
        let duration_s = self.cfg.baseline.as_secs();
        let holds = |r: &SpeedReference| {
            r.factory == factory && r.cooling == cooling && r.duration_s == duration_s
        };
        if let Some(measured) = self.go_reference.take().filter(holds) {
            return Some(measured);
        }
        let boot = self.bench.boot_id();
        let stored = self.session.as_ref()?.speed.reference.as_ref()?;
        let valid = !self.test_now && boot.is_some() && stored.boot == boot && holds(stored);
        valid.then(|| stored.clone())
    }

    /// The finished run on every core of a reference over `knobs` that was
    /// cut, where such a reference would be valid.
    fn half_reference(&self, knobs: &[KnobState]) -> Option<f64> {
        let boot = self.bench.boot_id();
        let half = self.session.as_ref()?.speed.half_reference.as_ref()?;
        let valid = !self.test_now
            && boot.is_some()
            && half.boot == boot
            && half.factory == measured_factory(knobs)
            && half.cooling == reference_cooling(knobs)
            && half.duration_s == self.cfg.baseline.as_secs();
        valid.then_some(half.all_core)
    }

    /// Stores the finished run of a reference over `knobs` that was cut, for
    /// the next pause. With the user at the computer it serves no other.
    /// `true` if it is a new one.
    fn keep_half_reference(&mut self, knobs: &[KnobState]) -> bool {
        let boot = self.bench.boot_id();
        if let Some(all_core) = self.half_read.take().filter(|&speed| shows_work(speed))
            && boot.is_some()
            && !self.test_now
            && let Some(session) = &mut self.session
        {
            let half = HalfReference {
                boot,
                factory: measured_factory(knobs),
                cooling: reference_cooling(knobs),
                duration_s: self.cfg.baseline.as_secs(),
                all_core,
            };
            let known = session.speed.half_reference.replace(half);
            return known != session.speed.half_reference;
        }
        false
    }

    /// Measures the speed at factory values with a candidate of the program's
    /// own, which is taken back whatever comes of it. The limit trial that is
    /// to be compared with it waits in its slot meanwhile, so that nothing
    /// that happens is taken for its doing, and is the pending one again
    /// after a good measurement. The caller holds the computer idle, and lets
    /// go of it before it waits for what is returned.
    pub(super) async fn measure_reference(
        &mut self,
        knobs: &[KnobState],
        token: &CancelToken,
    ) -> Result<Option<NotApplied>, MachineCrashed> {
        self.return_to_slot();
        self.closed_reference = None;
        self.half_read = self.half_reference(knobs);
        let end = match self.apply_factory(knobs).await {
            Ok(()) => self.run_reference(token, knobs).await?,
            Err(end) => end,
        };
        Ok(self.close_reference(end, knobs).await)
    }

    /// Puts every CPU knob to factory, and every cooling one that is kept
    /// slower than that, as a candidate that the stored mark tells from any
    /// other.
    async fn apply_factory(&mut self, knobs: &[KnobState]) -> Result<(), ReferenceEnd> {
        let blocked = |blocked| ReferenceEnd::NotApplied(NotApplied::Blocked(blocked));
        self.cleanup_candidate().await.map_err(blocked)?;
        let failures = self.store.failure_points().map_err(|e| {
            eprintln!("brain: {e}");
            blocked(self.bench_blocked())
        })?;
        let mut changes: Vec<KnobChange> = knobs
            .iter()
            .filter(|k| is_ceiling(&k.spec.id) || is_co(&k.spec.id))
            .map(|k| {
                let failed = failures.get(&k.spec.id).map_or(&[][..], Vec::as_slice);
                let factory = desired_target(k, k.lkg, StepBackTarget::Factory, failed);
                // Only a curve-optimizer value can be kept on the safe side.
                let keeps = is_co(&k.spec.id) && moved_away(&k.spec, k.lkg, factory);
                KnobChange {
                    knob: k.spec.id.clone(),
                    value: if keeps { k.lkg } else { factory },
                }
            })
            .collect();
        for (knob, value) in reference_cooling(knobs) {
            if knobs.iter().any(|k| k.spec.id == knob && k.lkg != value) {
                changes.push(KnobChange { knob, value });
            }
        }
        // The daemon keeps its own distance from values that failed on it:
        // each barred one is moved out of it once.
        let mut moved: Vec<KnobId> = Vec::new();
        loop {
            let error = match self.apply_reference(&changes, knobs, false).await? {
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
            if self.takes_stop(&error) {
                return Err(ReferenceEnd::Cut);
            }
            // Counts as with a trial: an answer that is lost each time would
            // have the measurement repeated without end.
            if matches!(error, HwdError::Unavailable(_)) {
                return Err(ReferenceEnd::Broken(NotRunReason::NoAnswer));
            }
            return Err(match self.unusable_daemon(&error) {
                Some(waits) => ReferenceEnd::NotApplied(waits),
                None => ReferenceEnd::Broken(NotRunReason::Refused),
            });
        }
    }

    /// Whether `error` says that the daemon was put back to factory and
    /// stopped, which stops tuning.
    pub(super) fn takes_stop(&mut self, error: &HwdError) -> bool {
        let stopped = matches!(error, HwdError::Api(ApiError::Stopped));
        if stopped && let Some(session) = &mut self.session {
            session.user_stopped = true;
            session.factory_reset_seen = true;
        }
        stopped
    }

    /// One try at applying `changes`. `Some` is the error of the daemon. With
    /// `gain` they are for the gain of the kept core values, and no limit
    /// trial waits for them.
    pub(super) async fn apply_reference(
        &mut self,
        changes: &[KnobChange],
        knobs: &[KnobState],
        gain: bool,
    ) -> Result<Option<HwdError>, ReferenceEnd> {
        let blocked = |blocked| ReferenceEnd::NotApplied(NotApplied::Blocked(blocked));
        let id = match self.hwd.reserve_candidate().await {
            Ok(id) => id,
            Err(e) => return Err(blocked(self.hwd_blocked(&e))),
        };
        let after_seq = match self.hwd.status().await {
            Ok(status) => status.last_event_seq,
            Err(e) => return Err(blocked(self.hwd_blocked(&e))),
        };
        let run = ReferenceRun {
            candidate_id: id.clone(),
            gain,
            applied_ms: self.clock.now_unix_ms(),
            applied_boot: self.bench.boot_id(),
            after_seq,
            failed: false,
            over: false,
            slept: false,
            stopped: false,
            unread: false,
            killed: false,
        };
        if let Some(session) = &mut self.session {
            session.end_attempts();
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
    async fn run_reference(
        &mut self,
        token: &CancelToken,
        knobs: &[KnobState],
    ) -> Result<ReferenceEnd, MachineCrashed> {
        let mut single_core = None;
        for (part, run) in self.measure_runs("", [self.half_read.is_some(), false], 0) {
            let window = match self.reference_run(&run, token, knobs, false).await? {
                Ok(window) => window,
                Err(end) => return Ok(end),
            };
            match part {
                Part::WarmUp => {}
                Part::AllCore => self.half_read = Some(window.iterations_per_s),
                Part::SingleCore => single_core = Some(window.iterations_per_s),
            }
        }
        Ok(match (self.half_read, single_core) {
            (Some(all_core), Some(single)) => ReferenceEnd::Measured([all_core, single]),
            _ => ReferenceEnd::Broken(NotRunReason::LoadFailed),
        })
    }

    /// One of these runs, or why the measurement ends with it. With `gain` it
    /// is not of a reference but of the gain of the kept core values.
    pub(super) async fn reference_run(
        &mut self,
        run: &BenchRun,
        token: &CancelToken,
        knobs: &[KnobState],
        gain: bool,
    ) -> Result<Result<WindowSummary, ReferenceEnd>, MachineCrashed> {
        let of = if gain { LoadOf::Gain } else { LoadOf::Trial };
        if self.inbox.is_pending() {
            return Ok(Err(ReferenceEnd::Cut));
        }
        if token.reason() == Some(Interrupt::UserReturned) {
            return Ok(Err(ReferenceEnd::Returned));
        }
        let seen = match self.watched_run(run, of, token, &[], false).await {
            Ok(seen) => seen,
            Err(e) => {
                eprintln!("brain: test run failed: {e}");
                return Ok(Err(ReferenceEnd::Broken(NotRunReason::LoadFailed)));
            }
        };
        // The mark is in the session: the daemon's event of the crash is
        // told by it at the next boot.
        if seen.interrupted == Some(Interrupt::Crashed) {
            return Err(MachineCrashed);
        }
        if seen.shows_error() {
            let fault = seen.load_fault();
            // Nothing that is kept is on: only this try of the gain failed.
            if gain && seen.mismatches == 0 && seen.kernel_errors.is_empty() {
                return Ok(Err(ReferenceEnd::Broken(NotRunReason::LoadFailed)));
            }
            let outcome = match &fault {
                None => hardware_failure(&seen.kernel_errors),
                Some(fault) => fault.outcome,
            };
            let applied_ms = self.session.as_ref().and_then(|s| {
                let run = s.speed.reference_run.as_ref()?;
                Some(run.applied_ms)
            });
            let late = |e: &KernelError| {
                applied_ms.is_some_and(|applied| self.found_late(e, applied, knobs))
            };
            // Those are told of as the measurement is closed.
            if fault.is_some() || !seen.kernel_errors.iter().all(late) {
                self.note_factory_failure(outcome, ConsultReason::ErrorEvent);
            }
            return Ok(Err(ReferenceEnd::Cut));
        }
        if self.inbox.stop_requested() {
            return Ok(Err(ReferenceEnd::Cut));
        }
        if seen.interrupted == Some(Interrupt::UserReturned) {
            return Ok(Err(ReferenceEnd::Returned));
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
                return Ok(Err(ReferenceEnd::NotApplied(blocked)));
            }
        };
        if !ours || seen.interrupted.is_some() {
            return Ok(Err(ReferenceEnd::Broken(NotRunReason::TakenBack)));
        }
        Ok(Ok(seen.window))
    }

    /// Whether `error`, which shows while the reference is on since
    /// `applied_ms`, may be of the values kept until then: the kernel finds a
    /// corrected one late, and a core that is kept off factory is more likely
    /// to raise one than the same core at factory.
    fn found_late(&self, error: &KernelError, applied_ms: u64, knobs: &[KnobState]) -> bool {
        let of_kept = |n: usize| {
            let name = format!("cpu.co.core{n}");
            let mut kept = knobs.iter().filter(|k| k.spec.id.as_str() == name);
            kept.any(|k| moved_away(&k.spec, k.factory, k.lkg))
        };
        error.at_unix_ms <= applied_ms.saturating_add(CHECK_INTERVAL_MS)
            && self
                .cores_named(std::slice::from_ref(error))
                .into_iter()
                .any(of_kept)
    }

    /// Takes the open reference off the hardware and returns its mark, with
    /// what the logs say of it. `Err` where the daemon cannot be asked.
    pub(super) async fn shut_reference(&mut self) -> Result<Option<ReferenceRun>, Blocked> {
        // A stop that is waiting must be stored before the daemon is asked.
        let stopping = self.inbox.stop_queued();
        if let Some(session) = &mut self.session {
            session.user_stopped |= stopping;
        }
        if self.reference_is_open()
            && let Reconciled::Blocked(blocked) = self.reconcile().await
        {
            return Err(blocked);
        }
        Ok(self.closed_reference.take())
    }

    /// Takes the reference off the hardware and makes of the measurement what
    /// its runs and the logs say. Where the daemon cannot be asked the mark
    /// stays, and the next reconciliation closes it. Returns what is to be
    /// waited for before the next try, if that is not in the slot.
    async fn close_reference(
        &mut self,
        end: ReferenceEnd,
        knobs: &[KnobState],
    ) -> Option<NotApplied> {
        let closed = match self.shut_reference().await {
            Ok(closed) => closed,
            Err(blocked) => return Some(NotApplied::Blocked(blocked)),
        };
        // Counted with the event already.
        let killed = closed.as_ref().is_some_and(|run| run.killed);
        let failed = closed.as_ref().is_some_and(|run| run.failed);
        let stopped_with = closed.as_ref().is_some_and(|run| run.stopped);
        let cut = |run: &ReferenceRun| run.slept || run.stopped;
        let sound = |run: &ReferenceRun| !run.failed && !run.unread && !cut(run);
        if closed.as_ref().is_some_and(sound) && self.keep_half_reference(knobs) {
            self.note_run_kept(true);
        }
        let stopped = self.session.as_ref().is_none_or(|s| s.user_stopped);
        if killed || failed || stopped {
            return None;
        }
        let end = match end {
            ReferenceEnd::Measured(..) if closed.as_ref().is_none_or(|run| run.unread) => {
                ReferenceEnd::Broken(NotRunReason::LogUnreadable)
            }
            // The computer slept or the daemon was stopped: that is no fault.
            ReferenceEnd::Broken(_) if closed.as_ref().is_some_and(cut) => ReferenceEnd::Cut,
            end => end,
        };
        match end {
            ReferenceEnd::Measured(speeds) if !is_reading(speeds) => {
                self.take_out_of_slot();
                self.count_unclear();
            }
            ReferenceEnd::Measured([all_core, single_core]) => {
                let measured = SpeedReference {
                    boot: self.bench.boot_id(),
                    factory: measured_factory(knobs),
                    cooling: reference_cooling(knobs),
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
                    session.speed.half_reference = None;
                }
                self.note_run_kept(!self.test_now);
                self.go_reference = Some(measured);
            }
            // The next try does not follow at once.
            ReferenceEnd::Cut => {
                self.hold_slot_back();
                let waiting = self.session.as_ref().and_then(|s| s.load_trial.as_ref());
                if stopped_with && let Some(changes) = waiting.map(|t| t.changes.clone()) {
                    self.note_orderly_end(&changes);
                }
            }
            ReferenceEnd::Returned => {
                self.note_return(self.measuring_needs());
            }
            ReferenceEnd::NotApplied(waits) => return Some(waits),
            ReferenceEnd::Broken(why) => self.break_for_reference(why),
        }
        None
    }

    /// The limit trial that waits for a reference could not be given one: an
    /// attempt of it that could not be carried out.
    fn break_for_reference(&mut self, why: NotRunReason) {
        self.take_out_of_slot();
        if self.running_limit_trial() {
            self.break_trial(ConsultReason::ErrorEvent, why);
        }
    }

    /// Closes the mark of the reference, which is off the hardware. One that
    /// the daemon died under, or in whose load the program `died`, may be what
    /// ends them, so that counts for the trial it was made for.
    pub(super) fn end_reference(&mut self, died: bool) {
        let Some(session) = &mut self.session else {
            return;
        };
        let mut run = session.speed.reference_run.take();
        if let Some(run) = &mut run {
            run.killed |= died;
        }
        if run
            .as_ref()
            .is_some_and(|run| run.killed && !run.failed && !run.gain)
        {
            self.take_out_of_slot();
            let trial = self.session.as_ref().and_then(|s| s.trial.as_ref());
            if self.running_limit_trial()
                && let Some(changes) = trial.map(|t| t.changes.clone())
            {
                self.repeat_after_end(Ended::Killed, &changes);
            }
        }
        self.closed_reference = run;
    }

    /// Reads the log of hardware errors for a measurement of the reference
    /// that is over. What it says up to when the reference went off, as told
    /// by `events` of a daemon whose newest is `newest_seq`, is not blamed on
    /// the kept values, which were not on then. Anything else in the log
    /// stays unread for the next look, which judges what is kept: later
    /// errors, and all of them where the end cannot be told or the log not
    /// be read. `Err` where the daemon has to be asked again first.
    pub(super) async fn look_behind_reference(
        &mut self,
        events: &[Event],
        newest_seq: u64,
    ) -> Result<(), Blocked> {
        let Some((run, since)) = self
            .session
            .as_ref()
            .and_then(|s| Some((s.speed.reference_run.clone()?, s.last_check_ms)))
        else {
            return Ok(());
        };
        // The log only has this boot's errors, and the reference was not on
        // in it.
        if let (Some(then), Some(now)) = (&run.applied_boot, &self.bench.boot_id())
            && then != now
        {
            return Ok(());
        }
        let end = match time_on(&run, events, newest_seq, self.clock.now_unix_ms()) {
            TimeOn::Never => return Ok(()),
            TimeOn::Until(end) => Some(end),
            TimeOn::Unknown => None,
        };
        let errors = match self.bench.errors_since(since).await {
            Ok(errors) => errors,
            Err(e) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                if let Some(session) = &mut self.session
                    && let Some(run) = &mut session.speed.reference_run
                {
                    run.unread = true;
                }
                return Ok(());
            }
        };
        let (mut earlier, mut later): (Vec<_>, Vec<_>) = errors
            .into_iter()
            .partition(|e| e.at_unix_ms < run.applied_ms);
        later.retain(|e| end.is_none_or(|end| e.at_unix_ms <= end));
        if !later.is_empty() {
            let knobs = match self.hwd.knobs().await {
                Ok(knobs) => knobs,
                Err(e) => return Err(self.hwd_blocked(&e)),
            };
            let (kept, its) = later
                .into_iter()
                .partition(|e| self.found_late(e, run.applied_ms, &knobs));
            let kept: Vec<KernelError> = kept;
            earlier.extend(kept);
            later = its;
        }
        // Those of the kept values go first: the mark can only be moved past
        // all of them. Where what is kept cannot be read the reference stays
        // open, or the later ones would be blamed on it at the next look.
        if end.is_some() && !earlier.is_empty() {
            let knobs = match self.hwd.knobs().await {
                Ok(knobs) => knobs,
                Err(e) => return Err(self.hwd_blocked(&e)),
            };
            self.take_up_errors(since, &earlier, Some(&knobs)).await;
            if let Some(session) = &mut self.session {
                add_reason(&mut session.pending_reasons, ConsultReason::ErrorEvent);
            }
        }
        if !later.is_empty() {
            self.note_factory_failure(hardware_failure(&later), ConsultReason::ErrorEvent);
        }
        if let Some(end) = end
            && let Some(session) = &mut self.session
        {
            session.last_check_ms = since.max(end.saturating_add(1));
        }
        Ok(())
    }

    /// Takes up `event` of the daemon where it is about a reference that has
    /// yet to be closed. `true` where that is all there is to it: the
    /// candidate was no trial, and the model is not to take it for one.
    pub(super) fn take_reference_event(&mut self, event: &Event, knobs: &[KnobState]) -> bool {
        let same_boot = self.heard_in_this_boot();
        let no_crash = self.no_crash.contains(&event.seq);
        let Some(run) = self
            .session
            .as_mut()
            .and_then(|s| s.speed.reference_run.as_mut())
            .filter(|run| !run.over)
        else {
            return false;
        };
        // An event with an owner says itself which candidate it is about.
        let own = match &event.candidate_id {
            Some(id) => *id == run.candidate_id,
            None => event.seq > run.after_seq,
        };
        if !own {
            return false;
        }
        match &event.kind {
            EventKind::CandidateCrashed { .. } => {
                run.over = true;
                let gain = run.gain;
                self.note_factory_failure(TrialOutcome::Crashed, ConsultReason::Crash);
                // A raised boost stayed on, and no core value did.
                if gain {
                    self.blame_kept_values(knobs, true);
                }
                true
            }
            EventKind::CandidateApplied { .. } => true,
            EventKind::CandidateReverted { reason } => {
                run.over = true;
                // The daemon ended, not the computer: nothing failed. An
                // orderly end is one more thing that nobody is asked about.
                run.killed = no_crash;
                run.slept = *reason == RevertReason::Sleep;
                run.stopped = same_boot && !no_crash && *reason == RevertReason::Shutdown;
                true
            }
            EventKind::CandidateDiscardedOnShutdown => {
                run.over = true;
                true
            }
            // Kept by hand: what that means for what is kept is still to be
            // made of the event.
            EventKind::CandidatePromoted { .. } => {
                run.over = true;
                false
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
    /// is no failure of the waiting trial's values, and the history of the
    /// brain records none; that trial says why it was not run. The second one
    /// stops limit trials. The daemon keeps a record of its own: after a
    /// crash, a factory value further from stability than the kept one counts
    /// as failed there. For a boost kept below factory that bars every raise
    /// above it. After an overheat it sets a fan kept slower to factory.
    fn note_factory_failure(&mut self, outcome: TrialOutcome, reason: ConsultReason) {
        let Some(session) = &mut self.session else {
            return;
        };
        let speed = &mut session.speed;
        match &mut speed.reference_run {
            Some(run) if !run.failed => run.failed = true,
            _ => return,
        }
        if speed.reference_run.as_ref().is_some_and(|run| run.gain) {
            return self.note_gain_failure(reason);
        }
        speed.reference = None;
        speed.half_reference = None;
        add_reason(&mut session.pending_reasons, reason);
        if let Some(trial) = &mut session.load_trial {
            trial.not_run.why = Some(NotRunReason::FailedAtFactory);
        }
        self.count_factory_failure(outcome);
        self.hold_slot_back();
        self.test_now = false;
    }

    /// The computer failed at factory values, while the speed was measured
    /// there or in a trial of limits at factory. The second time since the
    /// user started stops limit trials.
    pub(super) fn count_factory_failure(&mut self, outcome: TrialOutcome) {
        let Some(session) = &mut self.session else {
            return;
        };
        let speed = &mut session.speed;
        speed.factory_failures.push(outcome);
        if speed.factory_failures.len() >= MAX_FACTORY_FAILURES {
            let crashes = speed.factory_failures.iter();
            let stop = match crashes.clone().all(|f| *f == TrialOutcome::Crashed) {
                true => SpeedStop::FactoryCrash,
                false => SpeedStop::FactoryFailure,
            };
            self.stop_limit_trials(Some(stop));
        }
        // A computer that fails at factory leaves it in doubt what clean runs
        // under other values are worth.
        self.void_progress();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speeds_are_compared_unrounded_within_the_tolerance() {
        let whole = [1000.0, 10.0];
        for (trial, accepted, too_fast, too_slow) in [
            ([790.0, 10.0], 21, false, false),
            ([790.0 - 1e-10, 10.0], 21, false, false),
            ([789.999, 10.0], 21, false, true),
            ([1000.0, 7.9], 21, false, false),
            ([1000.0, 7.899], 21, false, true),
            // 3.4 percent shows as 3 and is more than 3 all the same.
            ([966.0, 10.0], 3, false, true),
            ([1030.0, 10.3], 3, false, false),
            ([1030.0 + 1e-10, 10.3], 3, false, false),
            ([1030.001, 10.0], 3, true, false),
            // What is accepted downward is not allowed upward.
            ([1040.0, 10.0], 50, true, false),
            ([700.0, 11.0], 3, true, true),
            ([1.0, 0.01], 100, false, false),
        ] {
            let expected = Pace { too_fast, too_slow };
            assert_eq!(pace(whole, trial, accepted), Some(expected), "{trial:?}");
        }
    }

    #[test]
    fn the_time_of_the_reference_is_told_by_its_own_events_alone() {
        use EventKind::{CandidateDiscardedOnShutdown, CandidateReverted};
        let promoted = || EventKind::CandidatePromoted {
            values: BTreeMap::new(),
        };
        let applied = || EventKind::CandidateApplied {
            values: BTreeMap::new(),
        };
        let reverted = || CandidateReverted {
            reason: RevertReason::HeartbeatLost,
        };
        let run = ReferenceRun {
            candidate_id: "reference".into(),
            gain: false,
            applied_ms: 100,
            applied_boot: None,
            after_seq: 5,
            failed: false,
            over: false,
            slept: false,
            stopped: false,
            unread: false,
            killed: false,
        };
        let cases = [
            (vec![], 5, TimeOn::Never),
            (vec![(6, 100, applied())], 6, TimeOn::Unknown),
            (
                vec![(6, 100, applied()), (7, 200, reverted())],
                7,
                TimeOn::Until(200),
            ),
            // Kept by hand.
            (vec![(7, 200, promoted())], 7, TimeOn::Until(200)),
            // One that was taken back earlier.
            (
                vec![(4, 100, applied()), (5, 150, reverted())],
                5,
                TimeOn::Never,
            ),
            // The first end is its own.
            (
                vec![(7, 200, reverted()), (9, 300, reverted())],
                9,
                TimeOn::Until(200),
            ),
            (vec![(7, 99, reverted())], 7, TimeOn::Unknown),
            (vec![(7, 1001, reverted())], 7, TimeOn::Unknown),
            (
                vec![(7, 200, CandidateDiscardedOnShutdown)],
                7,
                TimeOn::Unknown,
            ),
            // The daemon counts from the beginning again.
            (vec![(1, 200, reverted())], 1, TimeOn::Unknown),
        ];
        for (events, newest, expected) in cases {
            let events: Vec<Event> = events
                .into_iter()
                .map(|(seq, at_unix_ms, kind)| Event {
                    seq,
                    at_unix_ms,
                    candidate_id: None,
                    kind,
                })
                .collect();
            assert_eq!(time_on(&run, &events, newest, 1000), expected, "{events:?}");
        }
    }

    #[test]
    fn a_reading_that_shows_no_work_is_none() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for speeds in [[bad, 1.0], [1.0, bad]] {
                assert_eq!(pace([1.0, 1.0], speeds, 100), None);
                assert_eq!(pace(speeds, [1.0, 1.0], 100), None);
            }
        }
    }

    #[test]
    fn the_shown_loss_is_the_larger_one_rounded_up() {
        for (trial, shown) in [
            ([640.0, 6.4], 36),
            ([1000.0, 8.0], 20),
            ([1000.0, 10.0], 0),
            ([995.1, 10.0], 1),
            ([995.0, 10.0], 1),
            ([965.4, 10.0], 4),
            ([1100.0, 10.5], -5),
            ([1100.0, 10.49], -4),
        ] {
            assert_eq!(slowdown_pct([1000.0, 10.0], trial), shown, "{trial:?}");
        }
    }

    /// The whole percent say of every accepted loss what the readings do.
    #[test]
    fn the_shown_loss_is_above_what_is_accepted_where_the_readings_are() {
        let whole = [1000.0, 10.0];
        for step in 0..4000 {
            let speed = 700.0 + f64::from(step) * 0.1;
            for off in [-1e-3, -1e-10, 0.0, 1e-10, 1e-3] {
                let trial = [speed + off, 10.0];
                for accepted in [3, 5, 20, 21] {
                    let slow = pace(whole, trial, accepted).unwrap().too_slow;
                    let shown = slowdown_pct(whole, trial);
                    let above = i64::from(shown) > i64::from(accepted);
                    assert_eq!(above, slow, "{trial:?}, {accepted}: {shown}");
                }
            }
        }
    }
}
