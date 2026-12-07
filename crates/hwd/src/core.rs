//! Core operations of hwd on three sets of knob values:
//!
//! - **factory**: what the hardware held when hwd first saw it;
//! - **last-known-good (LKG)**: the newest setting that passed testing and
//!   was promoted; this is what hwd applies at boot;
//! - **candidate**: a setting under test. It is on the hardware but is never
//!   applied at boot.
//!
//! Every change is checked against the limit guard before anything is
//! written, and every write is read back where the knob allows it. When a
//! candidate cannot be kept, the hardware is taken back to LKG, then to
//! factory, and if even that fails hwd stops writing (monitor-only mode).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::time::Instant;

use aituner_hw_api::{HwError, HwModule};
use aituner_schema::{
    ApiError, Event, EventKind, Goal, KnobChange, KnobId, KnobSpec, KnobState, RevertReason,
    Sample, Status,
};

use crate::config::HwdConfig;
use crate::guard;
use crate::store::{self, EventLog, Store};

/// One value per knob.
type Values = BTreeMap<KnobId, i32>;

/// Why setting up an [`Hwd`] failed.
#[derive(Debug)]
pub enum SetupError {
    /// Two modules expose the same knob.
    DuplicateKnob(KnobId),
    /// A knob's current value could not be read.
    ReadKnob { knob: KnobId, error: HwError },
    /// The state directory could not be used.
    Io(io::Error),
}

/// Why writing values to the hardware did not take effect.
#[derive(Debug)]
enum WriteFailure {
    /// The knob reads back a different value than the one written.
    Mismatch { knob: KnobId, wrote: i32, read: i32 },
    /// The module returned an error.
    Hardware(String),
}

impl WriteFailure {
    fn revert_reason(&self) -> RevertReason {
        match self {
            WriteFailure::Mismatch { .. } => RevertReason::ReadbackMismatch,
            WriteFailure::Hardware(_) => RevertReason::HardwareError,
        }
    }

    fn into_api(self) -> ApiError {
        match self {
            WriteFailure::Mismatch { knob, wrote, read } => {
                ApiError::ReadbackMismatch { knob, wrote, read }
            }
            WriteFailure::Hardware(message) => ApiError::Hardware { message },
        }
    }
}

impl fmt::Display for WriteFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteFailure::Mismatch { knob, wrote, read } => {
                write!(f, "{knob} read back {read} after writing {wrote}")
            }
            WriteFailure::Hardware(message) => f.write_str(message),
        }
    }
}

/// A state file could not be saved. The socket protocol has no storage
/// error, so this is reported as a hardware error naming the file.
fn save_error(file: &str, e: io::Error) -> ApiError {
    ApiError::Hardware {
        message: format!("cannot save {file}: {e}"),
    }
}

/// Entries of `values` that differ from `base`.
fn differing(values: &Values, base: &Values) -> Values {
    values
        .iter()
        .filter(|(k, v)| base.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), *v))
        .collect()
}

/// The hardware daemon's state and the operations on it.
pub struct Hwd {
    cfg: HwdConfig,
    modules: Vec<Box<dyn HwModule>>,
    /// Each knob with the index of the module that owns it.
    knobs: BTreeMap<KnobId, (usize, KnobSpec)>,
    hardware_id: String,
    store: Store,
    events: EventLog,
    factory: Values,
    lkg: Values,
    /// Full set of candidate values (LKG with the tested changes on top).
    candidate: Option<Values>,
    /// Values believed to be on the hardware: updated after every write
    /// that succeeded, from the read-back value where there is one.
    on_hardware: Values,
    /// Values that failed per knob, mirrored in `failures.json`.
    failures: BTreeMap<KnobId, Vec<i32>>,
    goal: Option<Goal>,
    monitor_only: bool,
    guard_tripped: bool,
    stopped: bool,
    last_heartbeat: Instant,
    /// When the current LKG was put on the hardware, if it differs from
    /// factory; used to decide when it counts as stable.
    lkg_applied_at: Option<Instant>,
}

impl Hwd {
    /// Builds an `Hwd` straight from modules: reads factory values from the
    /// hardware, sets LKG to them and runs none of the boot-time checks.
    #[cfg(test)]
    pub(crate) fn for_test(modules: Vec<Box<dyn HwModule>>, store: Store, cfg: HwdConfig) -> Hwd {
        Self::assemble(modules, store, cfg, Instant::now()).expect("test hardware sets up")
    }

    /// Setup shared by every constructor: maps each knob to its module
    /// (refusing a knob exposed twice), builds the hardware id from the
    /// sorted module ids, reads the factory values and opens the event log.
    /// Goes monitor-only when no module exposes a writable knob.
    #[cfg(test)]
    fn assemble(
        mut modules: Vec<Box<dyn HwModule>>,
        store: Store,
        cfg: HwdConfig,
        now: Instant,
    ) -> Result<Hwd, SetupError> {
        let mut knobs = BTreeMap::new();
        for (index, module) in modules.iter().enumerate() {
            for spec in module.knobs() {
                if knobs.contains_key(&spec.id) {
                    return Err(SetupError::DuplicateKnob(spec.id));
                }
                knobs.insert(spec.id.clone(), (index, spec));
            }
        }

        let mut ids: Vec<String> = modules.iter().map(|m| m.hardware_id()).collect();
        ids.sort();
        let hardware_id = ids.join("+");
        let monitor_only = knobs.is_empty();

        let mut factory = Values::new();
        for (id, (index, _)) in &knobs {
            let value = modules[*index]
                .read_knob(id)
                .map_err(|error| SetupError::ReadKnob {
                    knob: id.clone(),
                    error,
                })?;
            factory.insert(id.clone(), value);
        }

        let events = EventLog::open(&store).map_err(SetupError::Io)?;
        Ok(Hwd {
            cfg,
            modules,
            knobs,
            hardware_id,
            store,
            events,
            lkg: factory.clone(),
            on_hardware: factory.clone(),
            factory,
            candidate: None,
            failures: BTreeMap::new(),
            goal: None,
            monitor_only,
            guard_tripped: false,
            stopped: false,
            last_heartbeat: now,
            lkg_applied_at: None,
        })
    }

    /// Configuration the daemon runs with.
    pub fn config(&self) -> &HwdConfig {
        &self.cfg
    }

    /// Time of the last heartbeat (or of the last applied candidate).
    pub fn last_heartbeat(&self) -> Instant {
        self.last_heartbeat
    }

    /// When the current LKG was put on the hardware, if it is not factory.
    pub fn lkg_applied_at(&self) -> Option<Instant> {
        self.lkg_applied_at
    }

    /// Current daemon state.
    pub fn status(&self) -> Status {
        Status {
            goal: self.goal,
            monitor_only: self.monitor_only,
            guard_tripped: self.guard_tripped,
            stopped: self.stopped,
            candidate_active: self.candidate.is_some(),
            hardware_id: self.hardware_id.clone(),
            last_event_seq: self.events.last_seq(),
        }
    }

    /// Every knob with its factory, LKG and current value and the range the
    /// current goal allows.
    pub fn knobs(&self) -> Vec<KnobState> {
        self.knobs
            .iter()
            .filter_map(|(id, (_, spec))| {
                let factory = *self.factory.get(id)?;
                let lkg = self.lkg.get(id).copied().unwrap_or(factory);
                let current = self.on_hardware.get(id).copied().unwrap_or(lkg);
                let bounds = guard::effective_bounds(spec, factory, self.goal);
                Some(KnobState {
                    spec: spec.clone(),
                    factory,
                    lkg,
                    current,
                    effective_min: bounds.min,
                    effective_max: bounds.max,
                })
            })
            .collect()
    }

    /// Telemetry of every module. A module that fails is left out, and so is
    /// any sample that is not a finite number.
    pub fn telemetry(&mut self) -> Vec<Sample> {
        self.modules
            .iter_mut()
            .filter_map(|m| m.telemetry().ok())
            .flatten()
            .filter(|s| s.value.is_finite())
            .collect()
    }

    /// Events with a sequence number greater than `seq`.
    pub fn events_since(&self, seq: u64) -> Vec<Event> {
        self.events.since(seq)
    }

    /// Selects a goal and lets tuning continue after a stop. Leaving
    /// `push_limits` brings every knob that may exceed factory only under
    /// that goal back to factory: on the hardware, in LKG and in the
    /// candidate. This happens before the goal is saved, so no raised value
    /// is left on disk under the new goal.
    pub fn set_goal(&mut self, goal: Goal) -> Result<(), ApiError> {
        let snapped = if goal == Goal::PushLimits {
            Vec::new()
        } else {
            self.snap_raised_limits()?
        };
        self.store
            .write_json(store::GOAL, &goal)
            .map_err(|e| save_error(store::GOAL, e))?;
        let from = self.goal.replace(goal);
        self.stopped = false;
        self.log(EventKind::GoalChanged { from, to: goal });
        if !snapped.is_empty() {
            self.log(EventKind::LimitsSnappedToFactory { knobs: snapped });
        }
        Ok(())
    }

    /// Puts a candidate on the hardware: the current candidate (or LKG)
    /// with `changes` on top. Nothing is written unless every change passes
    /// the limit guard.
    pub fn apply_candidate(
        &mut self,
        changes: &[KnobChange],
        now: Instant,
    ) -> Result<(), ApiError> {
        if self.monitor_only {
            return Err(ApiError::MonitorOnly);
        }
        if self.guard_tripped {
            return Err(ApiError::GuardTripped);
        }
        if self.stopped {
            return Err(ApiError::Stopped);
        }
        let Some(goal) = self.goal else {
            return Err(ApiError::NoGoal);
        };
        if changes.is_empty() {
            return Err(ApiError::EmptyChange);
        }

        let base = self.candidate.as_ref().unwrap_or(&self.lkg).clone();
        let next = match self.check_changes(&base, goal, changes) {
            Ok(next) => next,
            Err(error) => {
                self.log(EventKind::ChangeRejected {
                    error: error.clone(),
                });
                return Err(error);
            }
        };

        // The marker must be on disk before the hardware changes, so a crash
        // in between is seen at the next boot.
        self.store
            .write_json(store::CANDIDATE, &next)
            .map_err(|e| save_error(store::CANDIDATE, e))?;
        let changed = differing(&next, &base);
        let applied = differing(&next, &self.lkg);
        self.candidate = Some(next);
        if let Err(failure) = self.write_verified(&changed) {
            return Err(self.recover(failure));
        }
        self.last_heartbeat = now;
        self.log(EventKind::CandidateApplied { values: applied });
        Ok(())
    }

    /// Makes the candidate the new LKG once every changed knob keeps the
    /// required margin from the values that failed before. `now` is kept as
    /// the time the new LKG took effect.
    pub fn promote_candidate(&mut self, now: Instant) -> Result<(), ApiError> {
        let Some(candidate) = self.candidate.clone() else {
            return Err(ApiError::NoCandidate);
        };
        let promoted = differing(&candidate, &self.lkg);
        for (id, &value) in &promoted {
            let Some((_, spec)) = self.knobs.get(id) else {
                continue;
            };
            let failed = self.failures.get(id).map(Vec::as_slice).unwrap_or(&[]);
            if let Err(rejection) = guard::check_margin(spec, value, failed) {
                let error = ApiError::KnobRejected {
                    knob: id.clone(),
                    rejection,
                };
                self.log(EventKind::ChangeRejected {
                    error: error.clone(),
                });
                return Err(error);
            }
        }

        self.store
            .write_json(store::LKG, &candidate)
            .map_err(|e| save_error(store::LKG, e))?;
        self.lkg = candidate;
        self.drop_candidate();
        self.lkg_applied_at = Some(now);
        self.log(EventKind::CandidatePromoted { values: promoted });
        Ok(())
    }

    /// Takes the candidate off the hardware and goes back to LKG.
    pub fn revert_to_lkg(&mut self, reason: RevertReason) -> Result<(), ApiError> {
        if self.candidate.is_none() {
            return Err(ApiError::NoCandidate);
        }
        self.fall_back();
        self.log(EventKind::CandidateReverted { reason });
        Ok(())
    }

    /// Records every candidate value that differs from LKG as a failure
    /// point, then goes back to LKG. The note is not stored; the caller
    /// keeps its own history.
    pub fn mark_candidate_failed(&mut self, _note: String) -> Result<(), ApiError> {
        let Some(candidate) = &self.candidate else {
            return Err(ApiError::NoCandidate);
        };
        for (id, value) in differing(candidate, &self.lkg) {
            let list = self.failures.entry(id).or_default();
            if !list.contains(&value) {
                list.push(value);
            }
        }
        if let Err(e) = self.store.write_json(store::FAILURES, &self.failures) {
            // The failures stay in memory and keep guarding promotion; going
            // back to LKG matters more than this file.
            eprintln!("hwd: cannot save {}: {e}", store::FAILURES);
        }
        self.revert_to_lkg(RevertReason::MarkedFailed)
    }

    /// Puts factory values on the hardware, makes them the LKG, drops the
    /// candidate and stops tuning until a goal is set again. Known failure
    /// points are kept. In monitor-only mode nothing is written.
    pub fn factory_reset(&mut self) -> Result<(), ApiError> {
        if self.monitor_only {
            return Ok(());
        }
        let factory = self.factory.clone();
        let written = self.write_verified(&factory);
        let saved = self.store.write_json(store::LKG, &factory);
        self.lkg = factory;
        self.lkg_applied_at = None;
        self.drop_candidate();
        self.stopped = true;

        if let Err(failure) = written {
            if let WriteFailure::Mismatch { knob, wrote, read } = &failure {
                self.log(EventKind::ReadbackMismatch {
                    knob: knob.clone(),
                    wrote: *wrote,
                    read: *read,
                });
            }
            self.monitor_only = true;
            self.log(EventKind::RevertFailed {
                message: format!("restoring factory values failed: {failure}"),
            });
            return Err(failure.into_api());
        }
        self.log(EventKind::FactoryReset);
        saved.map_err(|e| save_error(store::LKG, e))
    }

    /// Checks `changes` against `base` without touching anything and returns
    /// the resulting full set of values.
    fn check_changes(
        &self,
        base: &Values,
        goal: Goal,
        changes: &[KnobChange],
    ) -> Result<Values, ApiError> {
        let mut next = base.clone();
        let mut seen = BTreeSet::new();
        for change in changes {
            if !seen.insert(&change.knob) {
                return Err(ApiError::DuplicateKnob {
                    knob: change.knob.clone(),
                });
            }
            let unknown = || ApiError::UnknownKnob {
                knob: change.knob.clone(),
            };
            let (_, spec) = self.knobs.get(&change.knob).ok_or_else(unknown)?;
            let factory = *self.factory.get(&change.knob).ok_or_else(unknown)?;
            let current = base.get(&change.knob).copied().unwrap_or(factory);
            guard::check_change(spec, factory, current, Some(goal), change.value).map_err(
                |rejection| ApiError::KnobRejected {
                    knob: change.knob.clone(),
                    rejection,
                },
            )?;
            next.insert(change.knob.clone(), change.value);
        }
        Ok(next)
    }

    /// Brings knobs that may exceed factory only under `push_limits` back to
    /// factory wherever they are above it: in LKG, in the candidate or on
    /// the hardware. A knob whose hardware value cannot be read is brought
    /// back too. Returns the knobs that changed, in order.
    fn snap_raised_limits(&mut self) -> Result<Vec<KnobId>, ApiError> {
        let limited: Vec<(KnobId, i32)> = self
            .knobs
            .iter()
            .filter(|(_, (_, spec))| spec.above_factory_requires_push_limits)
            .filter_map(|(id, _)| Some((id.clone(), *self.factory.get(id)?)))
            .collect();
        let mut target = Values::new();
        for (id, factory) in limited {
            let above = |values: Option<&Values>| {
                values
                    .and_then(|v| v.get(&id))
                    .is_some_and(|&v| v > factory)
            };
            let on_hardware_above =
                !self.monitor_only && self.read(&id).is_none_or(|v| v > factory);
            if above(Some(&self.lkg)) || above(self.candidate.as_ref()) || on_hardware_above {
                target.insert(id, factory);
            }
        }
        if target.is_empty() {
            return Ok(Vec::new());
        }

        let mut lkg = self.lkg.clone();
        lkg.extend(target.clone());
        self.store
            .write_json(store::LKG, &lkg)
            .map_err(|e| save_error(store::LKG, e))?;
        self.lkg = lkg;
        if let Some(mut candidate) = self.candidate.clone() {
            candidate.extend(target.clone());
            self.store
                .write_json(store::CANDIDATE, &candidate)
                .map_err(|e| save_error(store::CANDIDATE, e))?;
            self.candidate = Some(candidate);
        }
        if !self.monitor_only
            && let Err(failure) = self.write_verified(&target)
        {
            return Err(self.recover(failure));
        }
        Ok(target.into_keys().collect())
    }

    /// Reads a knob from its module; `None` if it cannot be read.
    fn read(&mut self, id: &KnobId) -> Option<i32> {
        let (index, _) = self.knobs.get(id)?;
        self.modules[*index].read_knob(id).ok()
    }

    /// Writes `values` in order and reads back every knob that supports it.
    /// Stops at the first failure.
    fn write_verified(&mut self, values: &Values) -> Result<(), WriteFailure> {
        for (id, &value) in values {
            let Some(&(index, ref spec)) = self.knobs.get(id) else {
                return Err(WriteFailure::Hardware(format!("unknown knob {id}")));
            };
            let readback = spec.readback;
            let module = &mut self.modules[index];
            module
                .write_knob(id, value)
                .map_err(|e| WriteFailure::Hardware(format!("writing {id}: {e}")))?;
            if !readback {
                self.on_hardware.insert(id.clone(), value);
                continue;
            }
            let read = module
                .read_knob(id)
                .map_err(|e| WriteFailure::Hardware(format!("reading {id}: {e}")))?;
            self.on_hardware.insert(id.clone(), read);
            if read != value {
                return Err(WriteFailure::Mismatch {
                    knob: id.clone(),
                    wrote: value,
                    read,
                });
            }
        }
        Ok(())
    }

    /// After a write did not take effect: records a mismatch, takes the
    /// hardware back to LKG and, if a candidate was active, records why it
    /// was dropped. Returns the error for the caller.
    fn recover(&mut self, failure: WriteFailure) -> ApiError {
        if let WriteFailure::Mismatch { knob, wrote, read } = &failure {
            self.log(EventKind::ReadbackMismatch {
                knob: knob.clone(),
                wrote: *wrote,
                read: *read,
            });
        }
        let had_candidate = self.candidate.is_some();
        self.fall_back();
        if had_candidate {
            self.log(EventKind::CandidateReverted {
                reason: failure.revert_reason(),
            });
        }
        failure.into_api()
    }

    /// Writes LKG to every knob; if that fails, factory. If factory fails
    /// too, hwd stops writing to hardware. The candidate is dropped in every
    /// case.
    fn fall_back(&mut self) {
        let lkg = self.lkg.clone();
        if let Err(to_lkg) = self.write_verified(&lkg) {
            let factory = self.factory.clone();
            if let Err(to_factory) = self.write_verified(&factory) {
                self.monitor_only = true;
                self.log(EventKind::RevertFailed {
                    message: format!(
                        "restoring last-known-good failed ({to_lkg}); restoring factory failed ({to_factory})"
                    ),
                });
            }
        }
        self.drop_candidate();
    }

    /// Forgets the candidate and deletes its marker.
    fn drop_candidate(&mut self) {
        self.candidate = None;
        if let Err(e) = self.store.remove(store::CANDIDATE) {
            // A marker left behind only makes the next boot treat the
            // candidate as interrupted; the hardware is already safe.
            eprintln!("hwd: cannot remove {}: {e}", store::CANDIDATE);
        }
    }

    /// Appends an event. A failure to record it never stops the operation.
    fn log(&mut self, kind: EventKind) {
        if let Err(e) = self.events.push(kind) {
            eprintln!("hwd: cannot record event: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use aituner_hw_api::{HwError, HwModule};
    use aituner_hw_sim::{SimConfig, SimHandle, build};
    use aituner_schema::{
        ApiError, EventKind, Goal, KnobChange, KnobId, KnobSpec, KnobState, Rejection,
        RevertReason, Sample, ThermalLimit,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::config::HwdConfig;
    use crate::store::{self, ReadOutcome, Store};

    const C3: &str = "cpu.co.core3";
    const BOOST: &str = "cpu.boost_override_mhz";
    const POWER: &str = "gpu.power_limit_w";

    fn k(s: &str) -> KnobId {
        s.parse().unwrap()
    }

    fn ch(knob: &str, value: i32) -> KnobChange {
        KnobChange {
            knob: k(knob),
            value,
        }
    }

    fn test_cfg(dir: &TempDir) -> HwdConfig {
        HwdConfig {
            socket_path: dir.path().join("hwd.sock"),
            state_dir: dir.path().join("state"),
            ..HwdConfig::default()
        }
    }

    fn rig(cfg: SimConfig) -> (Hwd, SimHandle, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (modules, sim) = build(&cfg);
        let hcfg = test_cfg(&dir);
        let store = Store::open(&hcfg.state_dir).unwrap();
        (Hwd::for_test(modules, store, hcfg), sim, dir)
    }

    fn state_dir(dir: &TempDir) -> std::path::PathBuf {
        dir.path().join("state")
    }

    fn state_store(dir: &TempDir) -> Store {
        Store::open(&state_dir(dir)).unwrap()
    }

    fn kinds(h: &Hwd) -> Vec<EventKind> {
        h.events_since(0).into_iter().map(|e| e.kind).collect()
    }

    fn last_kind(h: &Hwd) -> EventKind {
        kinds(h).pop().expect("at least one event")
    }

    fn knob(h: &Hwd, id: &str) -> KnobState {
        h.knobs()
            .into_iter()
            .find(|s| s.spec.id.as_str() == id)
            .unwrap_or_else(|| panic!("no knob {id}"))
    }

    fn file_lkg(dir: &TempDir) -> BTreeMap<KnobId, i32> {
        match state_store(dir).read_json(store::LKG) {
            ReadOutcome::Ok(v) => v,
            other => panic!("lkg.json not readable: {other:?}"),
        }
    }

    fn file_candidate(dir: &TempDir) -> BTreeMap<KnobId, i32> {
        match state_store(dir).read_json(store::CANDIDATE) {
            ReadOutcome::Ok(v) => v,
            other => panic!("candidate.pending not readable: {other:?}"),
        }
    }

    fn file_failures(dir: &TempDir) -> BTreeMap<KnobId, Vec<i32>> {
        match state_store(dir).read_json(store::FAILURES) {
            ReadOutcome::Ok(v) => v,
            other => panic!("failures.json not readable: {other:?}"),
        }
    }

    fn candidate_marker(dir: &TempDir) -> bool {
        state_dir(dir).join(store::CANDIDATE).exists()
    }

    fn ready() -> (Hwd, SimHandle, TempDir) {
        let (mut h, sim, dir) = rig(SimConfig::default());
        h.set_goal(Goal::CoolPerformance).unwrap();
        (h, sim, dir)
    }

    #[test]
    fn apply_requires_goal() {
        let (mut h, sim, _dir) = rig(SimConfig::default());
        let now = Instant::now();
        assert_eq!(h.apply_candidate(&[ch(C3, -5)], now), Err(ApiError::NoGoal));
        assert_eq!(sim.value(&k(C3)), 0);
    }

    #[test]
    fn apply_writes_and_marks() {
        let (mut h, sim, dir) = ready();
        let now = Instant::now() + Duration::from_secs(7);
        assert_eq!(h.apply_candidate(&[ch(C3, -5)], now), Ok(()));
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(h.status().candidate_active);
        assert!(candidate_marker(&dir));

        // The marker holds every knob, not only the changed one.
        let marker = file_candidate(&dir);
        assert_eq!(marker.len(), 11);
        assert_eq!(marker[&k(C3)], -5);
        assert_eq!(marker[&k(POWER)], 285);

        assert_eq!(h.last_heartbeat(), now);
        assert_eq!(
            last_kind(&h),
            EventKind::CandidateApplied {
                values: BTreeMap::from([(k(C3), -5)])
            }
        );
        let s = knob(&h, C3);
        assert_eq!((s.current, s.lkg, s.factory), (-5, 0, 0));
    }

    #[test]
    fn invalid_batch_writes_nothing() {
        let (mut h, sim, dir) = ready();
        let err = ApiError::KnobRejected {
            knob: k("cpu.co.core4"),
            rejection: Rejection::OutOfSafeRange { min: -40, max: 10 },
        };
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5), ch("cpu.co.core4", -41)], Instant::now()),
            Err(err.clone())
        );
        assert_eq!(sim.value(&k(C3)), 0);
        assert!(!h.status().candidate_active);
        assert!(!candidate_marker(&dir));
        assert_eq!(last_kind(&h), EventKind::ChangeRejected { error: err });
    }

    #[test]
    fn duplicate_and_empty() {
        let (mut h, sim, _dir) = ready();
        let now = Instant::now();
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5), ch(C3, -4)], now),
            Err(ApiError::DuplicateKnob { knob: k(C3) })
        );
        assert_eq!(h.apply_candidate(&[], now), Err(ApiError::EmptyChange));
        assert_eq!(
            h.apply_candidate(&[ch("cpu.co.core99", -5)], now),
            Err(ApiError::UnknownKnob {
                knob: k("cpu.co.core99")
            })
        );
        assert_eq!(sim.value(&k(C3)), 0);
        assert!(!h.status().candidate_active);
    }

    #[test]
    fn delta_is_measured_from_candidate_then_lkg() {
        let (mut h, sim, _dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        // -10 is 5 away from the candidate value -5.
        assert_eq!(h.apply_candidate(&[ch(C3, -10)], now), Ok(()));
        assert_eq!(sim.value(&k(C3)), -10);
        h.revert_to_lkg(RevertReason::Requested).unwrap();
        // Without a candidate the base is LKG (0), so -10 is too far.
        assert_eq!(
            h.apply_candidate(&[ch(C3, -10)], now),
            Err(ApiError::KnobRejected {
                knob: k(C3),
                rejection: Rejection::DeltaTooLarge { max: 5 },
            })
        );
    }

    #[test]
    fn second_apply_keeps_earlier_candidate_values() {
        let (mut h, sim, dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.apply_candidate(&[ch("cpu.co.core4", -3)], now).unwrap();
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(sim.value(&k("cpu.co.core4")), -3);
        let marker = file_candidate(&dir);
        assert_eq!(marker[&k(C3)], -5);
        assert_eq!(marker[&k("cpu.co.core4")], -3);
        assert_eq!(
            last_kind(&h),
            EventKind::CandidateApplied {
                values: BTreeMap::from([(k(C3), -5), (k("cpu.co.core4"), -3)])
            }
        );
    }

    #[test]
    fn promote_persists_lkg() {
        let (mut h, sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(h.promote_candidate(t1), Ok(()));
        assert_eq!(file_lkg(&dir)[&k(C3)], -5);
        assert!(!candidate_marker(&dir));
        assert!(!h.status().candidate_active);
        assert_eq!(knob(&h, C3).lkg, -5);
        assert_eq!(knob(&h, C3).current, -5);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(h.lkg_applied_at(), Some(t1));
        assert_eq!(
            last_kind(&h),
            EventKind::CandidatePromoted {
                values: BTreeMap::from([(k(C3), -5)])
            }
        );
        assert_eq!(h.promote_candidate(t1), Err(ApiError::NoCandidate));
    }

    #[test]
    fn revert_restores_lkg() {
        let (mut h, sim, dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(C3, -10)], now).unwrap();
        assert_eq!(sim.value(&k(C3)), -10);
        assert_eq!(h.revert_to_lkg(RevertReason::Requested), Ok(()));
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(!h.status().candidate_active);
        assert!(!candidate_marker(&dir));
        assert_eq!(knob(&h, C3).current, -5);
        assert_eq!(
            last_kind(&h),
            EventKind::CandidateReverted {
                reason: RevertReason::Requested
            }
        );
        assert_eq!(
            h.revert_to_lkg(RevertReason::Requested),
            Err(ApiError::NoCandidate)
        );
    }

    #[test]
    fn readback_mismatch_reverts() {
        let core2 = "cpu.co.core2";
        let (mut h, sim, dir) = rig(SimConfig {
            ignore_writes: vec![k(core2)],
            ..SimConfig::default()
        });
        h.set_goal(Goal::CoolPerformance).unwrap();
        let seq = h.status().last_event_seq;
        assert_eq!(
            h.apply_candidate(&[ch(core2, -5)], Instant::now()),
            Err(ApiError::ReadbackMismatch {
                knob: k(core2),
                wrote: -5,
                read: 0
            })
        );
        assert_eq!(sim.value(&k(core2)), 0);
        assert!(!h.status().candidate_active);
        assert!(!candidate_marker(&dir));
        assert!(!h.status().monitor_only);
        let new: Vec<_> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
        assert_eq!(
            new,
            vec![
                EventKind::ReadbackMismatch {
                    knob: k(core2),
                    wrote: -5,
                    read: 0
                },
                EventKind::CandidateReverted {
                    reason: RevertReason::ReadbackMismatch
                },
            ]
        );
    }

    #[test]
    fn hardware_error_on_apply_reverts() {
        let (mut h, sim, dir) = ready();
        sim.set_fail_writes(true);
        let seq = h.status().last_event_seq;
        let err = h.apply_candidate(&[ch(C3, -5)], Instant::now());
        assert!(matches!(err, Err(ApiError::Hardware { .. })), "{err:?}");
        assert!(!h.status().candidate_active);
        assert!(!candidate_marker(&dir));
        assert_eq!(sim.value(&k(C3)), 0);
        let new: Vec<_> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
        // Writes keep failing, so taking the hardware back fails as well.
        assert!(matches!(new[0], EventKind::RevertFailed { .. }), "{new:?}");
        assert_eq!(
            new[1],
            EventKind::CandidateReverted {
                reason: RevertReason::HardwareError
            }
        );
        assert!(h.status().monitor_only);
    }

    #[test]
    fn failure_enforces_margin_on_promote() {
        let (mut h, sim, dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(C3, -10)], now).unwrap();
        assert_eq!(h.mark_candidate_failed("froze".into()), Ok(()));
        assert_eq!(file_failures(&dir), BTreeMap::from([(k(C3), vec![-10])]));
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(
            last_kind(&h),
            EventKind::CandidateReverted {
                reason: RevertReason::MarkedFailed
            }
        );

        assert_eq!(h.apply_candidate(&[ch(C3, -8)], now), Ok(()));
        let err = ApiError::KnobRejected {
            knob: k(C3),
            rejection: Rejection::MarginTooSmall {
                failed_at: -10,
                min_margin_steps: 3,
            },
        };
        assert_eq!(h.promote_candidate(now), Err(err.clone()));
        assert_eq!(last_kind(&h), EventKind::ChangeRejected { error: err });
        // The refused candidate stays on the hardware.
        assert!(h.status().candidate_active);
        assert!(candidate_marker(&dir));
        assert_eq!(sim.value(&k(C3)), -8);
        assert_eq!(knob(&h, C3).lkg, -5);

        h.revert_to_lkg(RevertReason::Requested).unwrap();
        h.apply_candidate(&[ch(C3, -7)], now).unwrap();
        assert_eq!(h.promote_candidate(now), Ok(()));
        assert_eq!(file_lkg(&dir)[&k(C3)], -7);
    }

    #[test]
    fn mark_failed_needs_candidate_and_skips_known_values() {
        let (mut h, _sim, dir) = ready();
        let now = Instant::now();
        assert_eq!(
            h.mark_candidate_failed("x".into()),
            Err(ApiError::NoCandidate)
        );
        assert!(!state_dir(&dir).join(store::FAILURES).exists());
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.mark_candidate_failed("x".into()).unwrap();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.mark_candidate_failed("y".into()).unwrap();
        assert_eq!(file_failures(&dir), BTreeMap::from([(k(C3), vec![-5])]));
    }

    #[test]
    fn factory_reset_stops() {
        let (mut h, sim, dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch("cpu.co.core4", -5)], now).unwrap();
        assert_eq!(h.factory_reset(), Ok(()));
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(sim.value(&k("cpu.co.core4")), 0);
        assert_eq!(knob(&h, C3).lkg, 0);
        assert_eq!(file_lkg(&dir)[&k(C3)], 0);
        assert!(!candidate_marker(&dir));
        let st = h.status();
        assert!(st.stopped);
        assert!(!st.candidate_active);
        assert_eq!(last_kind(&h), EventKind::FactoryReset);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], now),
            Err(ApiError::Stopped)
        );
        h.set_goal(Goal::CoolQuiet).unwrap();
        assert!(!h.status().stopped);
        assert_eq!(h.apply_candidate(&[ch(C3, -5)], now), Ok(()));
    }

    #[test]
    fn factory_reset_keeps_failures() {
        let (mut h, _sim, dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.mark_candidate_failed(String::new()).unwrap();
        h.factory_reset().unwrap();
        assert_eq!(file_failures(&dir), BTreeMap::from([(k(C3), vec![-5])]));
    }

    #[test]
    fn goal_switch_snaps_raised_limits() {
        let (mut h, sim, dir) = rig(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::PushLimits).unwrap();
        h.apply_candidate(&[ch(BOOST, 50)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(POWER, 300)], now).unwrap();
        assert_eq!(sim.value(&k(BOOST)), 50);
        assert_eq!(sim.value(&k(POWER)), 300);

        let seq = h.status().last_event_seq;
        assert_eq!(h.set_goal(Goal::CoolQuiet), Ok(()));
        assert_eq!(sim.value(&k(BOOST)), 0);
        assert_eq!(sim.value(&k(POWER)), 285);
        assert_eq!(knob(&h, BOOST).lkg, 0);
        assert_eq!(file_lkg(&dir)[&k(BOOST)], 0);
        assert!(h.status().candidate_active);
        assert_eq!(file_candidate(&dir)[&k(POWER)], 285);
        assert_eq!(file_candidate(&dir)[&k(BOOST)], 0);
        assert_eq!(knob(&h, POWER).current, 285);
        assert_eq!(knob(&h, POWER).effective_max, 285);
        let new: Vec<_> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
        assert_eq!(
            new,
            vec![
                EventKind::GoalChanged {
                    from: Some(Goal::PushLimits),
                    to: Goal::CoolQuiet
                },
                EventKind::LimitsSnappedToFactory {
                    knobs: vec![k(BOOST), k(POWER)]
                },
            ]
        );
        assert_eq!(
            state_store(&dir).read_json::<Goal>(store::GOAL),
            ReadOutcome::Ok(Goal::CoolQuiet)
        );
    }

    #[test]
    fn goal_switch_without_raised_limits_snaps_nothing() {
        let (mut h, _sim, _dir) = rig(SimConfig::default());
        h.set_goal(Goal::PushLimits).unwrap();
        let seq = h.status().last_event_seq;
        h.set_goal(Goal::CoolQuiet).unwrap();
        let new: Vec<_> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
        assert_eq!(
            new,
            vec![EventKind::GoalChanged {
                from: Some(Goal::PushLimits),
                to: Goal::CoolQuiet
            }]
        );
    }

    #[test]
    fn knobs_report_goal_bounds() {
        let (mut h, _sim, _dir) = rig(SimConfig::default());
        let p = knob(&h, POWER);
        assert_eq!((p.factory, p.lkg, p.current), (285, 285, 285));
        assert_eq!((p.effective_min, p.effective_max), (100, 285));
        h.set_goal(Goal::PushLimits).unwrap();
        assert_eq!(knob(&h, POWER).effective_max, 314);
        assert_eq!(h.knobs().len(), 11);
    }

    #[test]
    fn status_reports_state() {
        let (mut h, _sim, _dir) = rig(SimConfig::default());
        let st = h.status();
        assert_eq!(st.hardware_id, "sim-cpu:8c+sim-gpu");
        assert_eq!(st.goal, None);
        assert!(!st.monitor_only && !st.guard_tripped && !st.stopped && !st.candidate_active);
        assert_eq!(st.last_event_seq, 0);
        h.set_goal(Goal::CoolQuiet).unwrap();
        let st = h.status();
        assert_eq!(st.goal, Some(Goal::CoolQuiet));
        assert_eq!(st.last_event_seq, 1);
    }

    #[test]
    fn monitor_only_refuses_writes() {
        let (mut h, _sim, dir) = rig(SimConfig {
            writable: false,
            ..SimConfig::default()
        });
        assert!(h.status().monitor_only);
        assert!(h.knobs().is_empty());
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::MonitorOnly)
        );
        assert_eq!(h.factory_reset(), Ok(()));
        assert!(!state_dir(&dir).join(store::LKG).exists());
        assert!(h.events_since(0).is_empty());
        assert!(!h.telemetry().is_empty());
    }

    #[test]
    fn revert_failure_goes_monitor_only() {
        let (mut h, sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        sim.set_fail_writes(true);
        assert_eq!(h.revert_to_lkg(RevertReason::Requested), Ok(()));
        assert!(h.status().monitor_only);
        assert!(!h.status().candidate_active);
        assert!(!candidate_marker(&dir));
        let all = kinds(&h);
        assert!(
            all.iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. })),
            "{all:?}"
        );
        assert_eq!(
            all.last(),
            Some(&EventKind::CandidateReverted {
                reason: RevertReason::Requested
            })
        );
        sim.set_fail_writes(false);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::MonitorOnly)
        );
    }

    #[test]
    fn telemetry_reads_every_module() {
        let (mut h, sim, _dir) = rig(SimConfig::default());
        let t = h.telemetry();
        assert_eq!(t.len(), 2 + 8 + 3);
        sim.set_fail_telemetry(true);
        assert!(h.telemetry().is_empty());
    }

    /// Module with fixed knobs and telemetry, for cases the simulator cannot
    /// produce.
    struct Fake {
        id: &'static str,
        knobs: Vec<KnobSpec>,
        samples: Result<Vec<Sample>, HwError>,
    }

    impl HwModule for Fake {
        fn name(&self) -> &str {
            self.id
        }
        fn hardware_id(&self) -> String {
            self.id.to_string()
        }
        fn writable(&self) -> bool {
            !self.knobs.is_empty()
        }
        fn knobs(&self) -> Vec<KnobSpec> {
            self.knobs.clone()
        }
        fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
            Err(HwError::UnknownKnob(id.clone()))
        }
        fn write_knob(&mut self, id: &KnobId, _value: i32) -> Result<(), HwError> {
            Err(HwError::UnknownKnob(id.clone()))
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.samples.clone()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            Vec::new()
        }
    }

    fn sample(metric: &str, value: f64) -> Sample {
        Sample {
            metric: metric.parse().unwrap(),
            value,
        }
    }

    #[test]
    fn telemetry_drops_non_finite_and_failed_modules() {
        let dir = tempfile::tempdir().unwrap();
        let modules: Vec<Box<dyn HwModule>> = vec![
            Box::new(Fake {
                id: "fake-a",
                knobs: Vec::new(),
                samples: Ok(vec![
                    sample("a.temp_c", 50.0),
                    sample("a.nan", f64::NAN),
                    sample("a.inf", f64::INFINITY),
                    sample("a.neg_inf", f64::NEG_INFINITY),
                ]),
            }),
            Box::new(Fake {
                id: "fake-b",
                knobs: Vec::new(),
                samples: Err(HwError::Device("gone".into())),
            }),
        ];
        let cfg = test_cfg(&dir);
        let store = Store::open(&cfg.state_dir).unwrap();
        let mut h = Hwd::for_test(modules, store, cfg);
        assert_eq!(h.telemetry(), vec![sample("a.temp_c", 50.0)]);
        assert_eq!(h.status().hardware_id, "fake-a+fake-b");
        assert!(h.status().monitor_only);
    }

    #[test]
    fn duplicate_knob_fails_setup() {
        let dir = tempfile::tempdir().unwrap();
        let (mut modules, _) = build(&SimConfig::default());
        let (more, _) = build(&SimConfig {
            gpu: false,
            ..SimConfig::default()
        });
        modules.extend(more);
        let cfg = test_cfg(&dir);
        let store = Store::open(&cfg.state_dir).unwrap();
        let Err(err) = Hwd::assemble(modules, store, cfg, Instant::now()) else {
            panic!("a knob exposed twice was accepted");
        };
        // The second CPU module's first knob is the first one seen twice.
        assert!(
            matches!(err, SetupError::DuplicateKnob(ref id) if id.as_str() == "cpu.co.core0"),
            "{err:?}"
        );
    }

    #[test]
    fn for_test_keeps_config_and_clock() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, _) = build(&SimConfig::default());
        let cfg = HwdConfig {
            heartbeat_timeout_s: 12,
            ..test_cfg(&dir)
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        let before = Instant::now();
        let h = Hwd::for_test(modules, store, cfg.clone());
        assert_eq!(h.config(), &cfg);
        assert!(h.last_heartbeat() >= before);
        assert_eq!(h.lkg_applied_at(), None);
    }
}
