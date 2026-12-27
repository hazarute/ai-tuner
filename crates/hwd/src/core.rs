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
//! While the boot-loop guard is tripped, factory values are the only ones
//! hwd writes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aituner_hw_api::{CheckError, HwError, HwModule};
use aituner_schema::{
    ApiError, CoolingEmergency, Event, EventKind, Goal, KnobChange, KnobId, KnobSpec, KnobState,
    RISK_TEXT_VERSION, Rejection, RevertReason, Sample, Status,
};

use crate::config::HwdConfig;
use crate::guard;
use crate::store::{
    self, BootFile, CandidateFile, ConsentFile, EventLog, FailuresFile, OwnChange, ReadOutcome,
    Store,
};

/// One value per knob.
pub(crate) type Values = BTreeMap<KnobId, i32>;

/// An opaque identity for checking whether an operation is still current.
pub(crate) fn operation_id() -> String {
    let state = std::collections::hash_map::RandomState::new();
    let mut first = state.build_hasher();
    first.write_u8(0);
    let mut second = state.build_hasher();
    second.write_u8(1);
    format!("{:016x}{:016x}", first.finish(), second.finish())
}

/// Why hwd does not write to hardware (monitor-only mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorReason {
    /// No module exposes a writable knob.
    NoWritableKnob,
    /// The saved factory values belong to other hardware.
    HardwareChanged,
    /// The saved factory values could not be read.
    FactoryCorrupt,
    /// Factory values are missing after a write already happened this boot.
    RestartNeeded,
    /// Restoring LKG and factory both failed. Only in this case does a
    /// factory reset still try to write factory values.
    RevertFailed,
}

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

/// Result of trying to apply boot or resume values to the hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapplyOutcome {
    /// Finished (values applied, monitor-only, or fell back after a non-transient error or last try).
    Done,
    /// Every failure was `NotReady` and retries remain.
    RetryLater,
}

/// Why a hardware write is being attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteIntent {
    /// Normal tuning write (boot/resume LKG, candidate, revert, snap).
    Normal,
    /// Allowed without risk consent, only for the capped factory value of
    /// each knob: a user-requested factory reset, and the cooling restore
    /// after a measured overheat.
    FactoryReset,
}

/// Why writing values to the hardware did not take effect.
#[derive(Debug)]
pub(crate) enum WriteFailure {
    /// The knob reads back a different value than the one written.
    Mismatch { knob: KnobId, wrote: i32, read: i32 },
    /// The module returned an error.
    Hardware(String),
    /// The module reported it is temporarily not ready.
    NotReady(String),
}

impl WriteFailure {
    fn revert_reason(&self) -> RevertReason {
        match self {
            WriteFailure::Mismatch { .. } => RevertReason::ReadbackMismatch,
            WriteFailure::Hardware(_) | WriteFailure::NotReady(_) => RevertReason::HardwareError,
        }
    }

    fn into_api(self) -> ApiError {
        match self {
            WriteFailure::Mismatch { knob, wrote, read } => {
                ApiError::ReadbackMismatch { knob, wrote, read }
            }
            WriteFailure::Hardware(message) | WriteFailure::NotReady(message) => {
                ApiError::hardware(message)
            }
        }
    }
}

impl fmt::Display for WriteFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteFailure::Mismatch { knob, wrote, read } => {
                write!(f, "{knob} read back {read} after writing {wrote}")
            }
            WriteFailure::Hardware(message) | WriteFailure::NotReady(message) => {
                f.write_str(message)
            }
        }
    }
}

/// A state file could not be saved. The socket protocol has no storage
/// error, so this is reported as a hardware error naming the file.
pub(crate) fn save_error(file: &str, e: io::Error) -> ApiError {
    ApiError::hardware(format!("cannot save {file}: {e}"))
}

/// The text of an error, without the "hardware error" prefix that
/// [`ApiError::Hardware`] adds when displayed.
pub(crate) fn error_text(e: &ApiError) -> String {
    match e {
        ApiError::Hardware { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// Combines the results of two steps that both ran. A single failure is
/// returned unchanged; when both failed, one hardware error carries the
/// text of each, so the second is not lost.
fn both(first: Result<(), ApiError>, second: Result<(), ApiError>) -> Result<(), ApiError> {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
        (Err(a), Err(b)) => Err(ApiError::hardware(format!(
            "{}; {}",
            error_text(&a),
            error_text(&b)
        ))),
    }
}

/// Every failure of a restore, as one line.
pub(crate) fn describe(failures: &[WriteFailure]) -> String {
    failures
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Outcome of bringing raised limits back to factory.
struct Snap {
    /// Knobs that were brought back, in order.
    knobs: Vec<KnobId>,
    /// Whether the hardware took the factory values.
    hardware: Result<(), ApiError>,
}

impl Default for Snap {
    /// Nothing was brought back.
    fn default() -> Self {
        Snap {
            knobs: Vec::new(),
            hardware: Ok(()),
        }
    }
}

/// Entries of `values` that differ from `base`.
pub(crate) fn differing(values: &Values, base: &Values) -> Values {
    values
        .iter()
        .filter(|(k, v)| base.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), *v))
        .collect()
}

/// The hardware daemon's state and the operations on it.
pub struct Hwd {
    pub(crate) cfg: HwdConfig,
    pub(crate) modules: Vec<Box<dyn HwModule>>,
    /// Each knob with the index of the module that owns it.
    pub(crate) knobs: BTreeMap<KnobId, (usize, KnobSpec)>,
    pub(crate) hardware_id: String,
    pub(crate) store: Store,
    pub(crate) events: EventLog,
    pub(crate) factory: Values,
    /// Stored factory values of the knobs not offered because factory is out
    /// of their range. Only [`HwModule::check_values`] sees them: what such a
    /// knob holds now may be a value hwd wrote itself.
    pub(crate) factory_hidden: Values,
    pub(crate) lkg: Values,
    /// Saved last-known-good values of knobs this run does not offer. They
    /// are written back with every save of `lkg.json`, so a knob that is
    /// missing for one boot does not lose its kept value.
    pub(crate) lkg_aside: Values,
    /// The knobs among `lkg_aside` whose saved value is not factory.
    pub(crate) aside_off_factory: Vec<KnobId>,
    /// Full set of candidate values (LKG with the tested changes on top).
    pub(crate) candidate: Option<Values>,
    /// Identity of an automatically applied candidate, also in its crash marker.
    pub(crate) candidate_id: Option<String>,
    pub(crate) reserved_candidate_id: Option<String>,
    /// Values believed to be on the hardware: updated after every write
    /// that succeeded, from the read-back value where there is one.
    pub(crate) on_hardware: Values,
    /// Values that failed per knob, mirrored in `failures.json`.
    pub(crate) failures: BTreeMap<KnobId, Vec<i32>>,
    pub(crate) goal: Option<Goal>,
    /// Set while hwd does not write to hardware, with the reason.
    pub(crate) monitor: Option<MonitorReason>,
    /// Set while writable real hardware exists and valid risk consent is absent.
    pub(crate) consent_required: bool,
    pub(crate) guard_tripped: bool,
    pub(crate) stopped: bool,
    pub(crate) factory_reset_id: String,
    /// The identity of the last start that followed no orderly shutdown,
    /// empty where none is known.
    pub(crate) unclean_start_id: String,
    pub(crate) last_heartbeat: Instant,
    /// When the current LKG was put on the hardware, if it differs from
    /// factory; used to decide when it counts as stable.
    pub(crate) lkg_applied_at: Option<Instant>,
    /// Set when a revert has just put a non-factory LKG back on the
    /// hardware; the next `tick` starts the stability window at its time.
    pub(crate) lkg_restart_pending: bool,
    /// Set while a cooling knob could not be written back to factory, with
    /// the emergency that asked for it: every `tick` tries again, and
    /// candidates are refused.
    pub(crate) cooling_owed: Option<CoolingEmergency>,
    /// Set while the LKG lowered to factory cooling values is not on disk.
    pub(crate) cooling_unsaved: bool,
    /// Set while the failure points of an overheat are not on disk.
    pub(crate) failures_unsaved: bool,
    /// Set once the current overheat is in the event log; a `tick` with no
    /// candidate does not record it again.
    pub(crate) trip_recorded: bool,
    /// Ticks in a row in which a limited temperature could not be read, not
    /// counting sleep and pending reapply.
    pub(crate) unreadable_ticks: u32,
    /// Set from the moment the computer goes to sleep until hwd has
    /// re-applied its values after waking; candidates are refused meanwhile.
    pub(crate) sleeping: bool,
    /// Set when boot or resume reapply failed solely with `NotReady` and
    /// retries are still pending; candidates are refused meanwhile.
    pub(crate) reapply_pending: bool,
    /// Monotonic generation bumped when a reapply cycle is cancelled, finished,
    /// or restarted so stale retry tasks exit without racing.
    pub(crate) reapply_gen: u64,
    /// Current boot identifier from `KernelLog::boot_id()`, when known and non-empty.
    pub(crate) boot_id: Option<String>,
    /// Real-hardware knob values captured before any write in this boot.
    pub(crate) boot_values: Values,
    /// Whether a valid `boot.json` for this boot has been persisted.
    pub(crate) boot_written_this_boot: bool,
    /// Set when a read at start waited the whole bound and the device still
    /// was not ready: the reads after it get a single try, so the wait is
    /// bounded once per start and not once per knob.
    start_wait_spent: bool,
    /// The candidate, by its identity, that a daemon killed in this boot left
    /// on the hardware. It ends as the boot values are written over it.
    pub(crate) left_candidate: Option<Option<String>>,
}

impl Hwd {
    /// Builds an `Hwd` straight from modules: reads factory values from the
    /// hardware, sets LKG to them and runs none of the boot-time checks.
    /// Writes no state file.
    #[cfg(test)]
    pub(crate) fn for_test(modules: Vec<Box<dyn HwModule>>, store: Store, cfg: HwdConfig) -> Hwd {
        let mut h =
            Self::assemble(modules, store, cfg, Instant::now()).expect("test hardware sets up");
        let factory = h.read_hardware().expect("test hardware reads");
        h.boot_values = factory
            .iter()
            .filter(|(id, _)| h.is_real_knob(id))
            .map(|(id, &v)| (id.clone(), v))
            .collect();
        h.lkg = factory.clone();
        h.on_hardware = factory.clone();
        h.factory = factory;
        h
    }

    /// Setup shared by every constructor: maps each knob to its module
    /// (refusing a knob exposed twice), builds the hardware id from the
    /// sorted module ids and opens the event log. A module that reports
    /// itself not writable contributes no knob, whatever it lists. Factory,
    /// LKG and on-hardware values start empty; the caller fills them. Goes
    /// monitor-only when no module exposes a writable knob.
    pub(crate) fn assemble(
        modules: Vec<Box<dyn HwModule>>,
        store: Store,
        cfg: HwdConfig,
        now: Instant,
    ) -> Result<Hwd, SetupError> {
        let mut knobs = BTreeMap::new();
        for (index, module) in modules.iter().enumerate() {
            if !module.writable() {
                continue;
            }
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
        let monitor = knobs.is_empty().then_some(MonitorReason::NoWritableKnob);

        let events =
            EventLog::open_with_limit(&store, cfg.event_log_max_bytes).map_err(SetupError::Io)?;
        let mut hwd = Hwd {
            cfg,
            modules,
            knobs,
            hardware_id,
            store,
            events,
            factory: Values::new(),
            factory_hidden: Values::new(),
            lkg: Values::new(),
            lkg_aside: Values::new(),
            aside_off_factory: Vec::new(),
            on_hardware: Values::new(),
            candidate: None,
            candidate_id: None,
            reserved_candidate_id: None,
            failures: BTreeMap::new(),
            goal: None,
            monitor,
            consent_required: false,
            guard_tripped: false,
            stopped: false,
            factory_reset_id: String::new(),
            unclean_start_id: String::new(),
            last_heartbeat: now,
            lkg_applied_at: None,
            lkg_restart_pending: false,
            cooling_owed: None,
            cooling_unsaved: false,
            failures_unsaved: false,
            trip_recorded: false,
            unreadable_ticks: 0,
            sleeping: false,
            reapply_pending: false,
            reapply_gen: 0,
            boot_id: None,
            boot_values: Values::new(),
            boot_written_this_boot: false,
            start_wait_spent: false,
            left_candidate: None,
        };
        if hwd.has_writable_real_hardware() {
            hwd.consent_required = !matches!(
                hwd.store.read_json::<ConsentFile>(store::CONSENT),
                ReadOutcome::Ok(file) if file.text_version == RISK_TEXT_VERSION
            );
        }
        Ok(hwd)
    }

    /// Reads the current value of every knob from the hardware.
    pub(crate) fn read_hardware(&mut self) -> Result<Values, SetupError> {
        let ids: Vec<KnobId> = self.knobs.keys().cloned().collect();
        self.read_knobs(&ids)
    }

    /// Reads the current value of each knob in `ids` from the hardware. A
    /// knob that still answers "not ready" after the bounded wait is not
    /// offered in this run: it is taken out of `knobs` and left out of the
    /// result, so its value reaches no file; its saved value is kept aside
    /// by the caller's set-aside step. Any other read error is returned.
    pub(crate) fn read_knobs(&mut self, ids: &[KnobId]) -> Result<Values, SetupError> {
        let mut values = Values::new();
        for id in ids {
            let unknown = || SetupError::ReadKnob {
                knob: id.clone(),
                error: HwError::UnknownKnob(id.clone()),
            };
            let (index, _) = self.knobs.get(id).ok_or_else(unknown)?;
            let index = *index;
            match self.read_waiting(index, id) {
                Ok(value) => {
                    values.insert(id.clone(), value);
                }
                Err(HwError::NotReady(why)) => {
                    eprintln!(
                        "hwd: {id} is still not ready at start ({why}); it is not offered in this run"
                    );
                    self.knobs.remove(id);
                    // Factory values loaded for it earlier in the start go
                    // too, so nothing is ever written to it in this run.
                    self.factory.remove(id);
                    self.on_hardware.remove(id);
                }
                Err(error) => {
                    return Err(SetupError::ReadKnob {
                        knob: id.clone(),
                        error,
                    });
                }
            }
        }
        Ok(values)
    }

    /// Reads one knob while hwd starts. A device that answers "not ready" is
    /// asked again, `start_read_retries` times at most, with
    /// `start_read_pause_ms` between the reads; any other answer ends it.
    /// The wait is spent once per start: after one read used it all up, the
    /// others get a single try.
    fn read_waiting(&mut self, index: usize, id: &KnobId) -> Result<i32, HwError> {
        let mut tries = 0;
        loop {
            match self.modules[index].read_knob(id) {
                Err(HwError::NotReady(why)) => {
                    if self.start_wait_spent || tries >= self.cfg.start_read_retries {
                        self.start_wait_spent = true;
                        return Err(HwError::NotReady(why));
                    }
                    tries += 1;
                    eprintln!("hwd: device not ready reading {id} at start ({why}), asking again");
                    if self.cfg.start_read_pause_ms > 0 {
                        std::thread::sleep(Duration::from_millis(self.cfg.start_read_pause_ms));
                    }
                }
                other => return other,
            }
        }
    }

    /// Reads the current value of a knob once more, after the start's own
    /// reads, under the same shared wait. Used for what the cooling watch
    /// learns: a knob that cannot be read stays offered.
    pub(crate) fn read_waiting_by_id(&mut self, id: &KnobId) -> Option<i32> {
        let index = self.knobs.get(id)?.0;
        self.read_waiting(index, id).ok()
    }

    /// Saves `values` as `lkg.json`, with the values of the knobs this run
    /// does not offer on top of them. This is the only place that writes the
    /// file, so none of those values is lost by a save.
    pub(crate) fn save_lkg(&self, values: &Values) -> io::Result<()> {
        if self.lkg_aside.is_empty() {
            return self.store.write_json(store::LKG, values);
        }
        let mut all = self.lkg_aside.clone();
        all.extend(values.iter().map(|(id, &v)| (id.clone(), v)));
        self.store.write_json(store::LKG, &all)
    }

    /// Forgets the values set aside, in memory; the next save leaves them
    /// out of `lkg.json`. Returns the knobs among them that were off factory.
    pub(crate) fn drop_lkg_aside(&mut self) -> Vec<KnobId> {
        self.lkg_aside.clear();
        std::mem::take(&mut self.aside_off_factory)
    }

    /// Accepts candidates again without touching the hardware. Used when the
    /// sleep notifications stop for good, so a missed wake-up cannot leave
    /// every candidate refused until restart.
    pub fn clear_sleeping(&mut self) {
        self.sleeping = false;
    }

    /// Whether the computer is currently asleep (waiting for resume).
    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    /// Whether a boot or resume reapply is still pending retries.
    pub fn reapply_pending(&self) -> bool {
        self.reapply_pending
    }

    /// Current reapply generation counter.
    pub fn reapply_gen(&self) -> u64 {
        self.reapply_gen
    }

    /// Whether any exposed writable knob belongs to a `real_hardware()` module.
    pub(crate) fn has_writable_real_hardware(&self) -> bool {
        self.knobs
            .values()
            .any(|(idx, _)| self.modules[*idx].real_hardware())
    }

    /// Whether hwd is in monitor-only mode.
    pub(crate) fn monitor_only(&self) -> bool {
        self.monitor.is_some() || self.consent_required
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
        self.status_at(Instant::now())
    }

    fn status_at(&self, now: Instant) -> Status {
        let lkg_stable_in_s = if self.lkg_is_factory() || self.store.exists(store::LKG_STABLE) {
            None
        } else {
            let window = Duration::from_secs(self.cfg.boot_loop_window_s);
            let elapsed = self
                .lkg_applied_at
                .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
            let remaining = window.saturating_sub(elapsed);
            Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0))
        };
        Status {
            goal: self.goal,
            monitor_only: self.monitor_only(),
            guard_tripped: self.guard_tripped,
            stopped: self.stopped,
            factory_reset_id: self.factory_reset_id.clone(),
            candidate_active: self.candidate.is_some(),
            candidate_id: self.candidate_id.clone(),
            hardware_id: self.hardware_id.clone(),
            last_event_seq: self.events.last_seq(),
            unclean_start_id: Some(self.unclean_start_id.clone()),
            real_hardware: self
                .knobs
                .values()
                .any(|(index, _)| self.modules[*index].real_hardware()),
            lkg_stable_in_s,
            kept_values_pending: self.reapply_pending,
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
    /// `highest_performance` brings every knob that may exceed factory only
    /// under that goal back to factory: on the hardware, in LKG and in the
    /// candidate. The lowered values are saved before the goal, so no raised
    /// value is left on disk under the new goal. If the hardware does not
    /// take the lowered values, the goal is still saved and the hardware
    /// error is returned afterwards. Tuning stays stopped if the stop
    /// marker cannot be removed; that error is returned too.
    pub fn set_goal(&mut self, goal: Goal) -> Result<(), ApiError> {
        self.reserved_candidate_id = None;
        let snap = if goal == Goal::HighestPerformance {
            Snap::default()
        } else {
            self.snap_raised_limits()?
        };
        self.store
            .write_json(store::GOAL, &goal)
            .map_err(|e| save_error(store::GOAL, e))?;
        let from = self.goal.replace(goal);
        let resumed = self.resume();
        self.log(EventKind::GoalChanged { from, to: goal });
        if !snap.knobs.is_empty() {
            self.log(EventKind::LimitsSnappedToFactory { knobs: snap.knobs });
        }
        both(snap.hardware, resumed)
    }

    /// Lets tuning continue after a stop: removes the stop marker, then
    /// clears the flag. If the marker cannot be removed, the flag stays set
    /// so that memory matches what the next start will load.
    fn resume(&mut self) -> Result<(), ApiError> {
        if self.stopped && !self.factory_reset_id.is_empty() {
            // Keep the reset visible to a pending start even after resuming.
            // Until the stop marker is removed it remains authoritative.
            self.store
                .write_json(store::LAST_FACTORY_RESET, &self.factory_reset_id)
                .map_err(|e| save_error(store::LAST_FACTORY_RESET, e))?;
        }
        self.store
            .remove(store::STOPPED)
            .map_err(|e| ApiError::hardware(format!("cannot remove {}: {e}", store::STOPPED)))?;
        self.stopped = false;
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
        self.reserved_candidate_id = None;
        self.apply_candidate_with_owner(changes, now, None)
    }

    pub(crate) fn apply_candidate_with_owner(
        &mut self,
        changes: &[KnobChange],
        now: Instant,
        candidate_id: Option<String>,
    ) -> Result<(), ApiError> {
        let mut writing = false;
        self.put_candidate_on(changes, now, candidate_id, &mut writing)
            .map_err(|error| match error {
                ApiError::Hardware { message, .. } => ApiError::Hardware {
                    message,
                    wrote: Some(writing),
                },
                error => error,
            })
    }

    /// [`Hwd::apply_candidate`]. `writing` is set before the first write.
    fn put_candidate_on(
        &mut self,
        changes: &[KnobChange],
        now: Instant,
        candidate_id: Option<String>,
        writing: &mut bool,
    ) -> Result<(), ApiError> {
        if self.consent_required {
            return Err(ApiError::ConsentRequired);
        }
        if self.monitor_only() {
            return Err(ApiError::MonitorOnly);
        }
        if self.sleeping {
            return Err(ApiError::Sleeping);
        }
        if self.reapply_pending {
            return Err(ApiError::hardware("boot/resume reapply pending"));
        }
        if self.cooling_owed.is_some() {
            return Err(ApiError::hardware("cooling restore pending"));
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
        self.save_candidate_marker(&self.lkg, &next, candidate_id.as_deref())?;
        let changed = differing(&next, &self.on_hardware);
        let applied = differing(&next, &self.lkg);
        self.candidate_id = candidate_id;
        self.candidate = Some(next);
        // From here LKG is no longer what the hardware holds, so time under
        // the candidate never counts toward LKG's stability.
        self.clear_lkg_window();
        *writing = true;
        if let Err(failure) = self.write_verified(&changed) {
            return Err(self.recover(failure));
        }
        self.last_heartbeat = now;
        self.log(EventKind::CandidateApplied { values: applied });
        Ok(())
    }

    /// Makes the candidate the new LKG once every changed knob keeps the
    /// required margin from the values that failed before. `now` is kept as
    /// the time the new LKG took effect, unless it equals factory. The
    /// stability marker is removed before the new LKG is saved, so the old
    /// LKG's marker never sits next to the new LKG; if it cannot be removed,
    /// nothing is promoted. The candidate marker is saved with the candidate
    /// as its own base before the new LKG is saved, so a crash before the
    /// marker is removed blames nothing for values that boot applies as LKG;
    /// if that fails, nothing is promoted either. If the candidate marker
    /// cannot be removed afterwards, the promote still holds and that error
    /// is returned.
    pub fn promote_candidate(&mut self, now: Instant) -> Result<(), ApiError> {
        let Some(candidate) = self.candidate.clone() else {
            return Err(ApiError::NoCandidate);
        };
        let promoted = differing(&candidate, &self.lkg);
        for (id, &value) in &promoted {
            let (Some((_, spec)), Some(&factory)) = (self.knobs.get(id), self.factory.get(id))
            else {
                continue;
            };
            let failed = self.failures.get(id).map(Vec::as_slice).unwrap_or(&[]);
            if let Err(rejection) = guard::check_margin(spec, factory, value, failed) {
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
            .remove(store::LKG_STABLE)
            .map_err(|e| ApiError::hardware(format!("cannot remove {}: {e}", store::LKG_STABLE)))?;
        self.save_candidate_marker(&candidate, &candidate, self.candidate_id.as_deref())?;
        self.save_lkg(&candidate)
            .map_err(|e| save_error(store::LKG, e))?;
        self.lkg = candidate;
        let removed = self.drop_candidate();
        self.clear_lkg_window();
        if !self.lkg_is_factory() {
            self.lkg_applied_at = Some(now);
        }
        self.log(EventKind::CandidatePromoted { values: promoted });
        removed
    }

    /// Forgets when LKG was applied, including a pending restart, so the
    /// stability window starts again only when LKG is next put on.
    pub(crate) fn clear_lkg_window(&mut self) {
        self.lkg_applied_at = None;
        self.lkg_restart_pending = false;
    }

    /// Takes the candidate off the hardware and goes back to LKG, or to
    /// factory while the boot-loop guard is tripped. Returns an error when
    /// LKG could not be restored, also when factory values were put on the
    /// hardware instead.
    pub fn revert_to_lkg(&mut self, reason: RevertReason) -> Result<(), ApiError> {
        if self.candidate.is_none() {
            return Err(ApiError::NoCandidate);
        }
        let result = self.fall_back();
        self.log(EventKind::CandidateReverted { reason });
        result
    }

    /// Factory values of the cooling knobs (`factory_on_overheat`) whose LKG
    /// or hardware value differs from factory in either direction. The
    /// temperature check is active for every one of them.
    pub(crate) fn cooling_off_factory(&self) -> Values {
        self.knobs
            .iter()
            .filter(|(_, (_, spec))| spec.factory_on_overheat)
            .filter_map(|(id, _)| {
                let factory = *self.factory.get(id)?;
                let off = |values: &Values| values.get(id).is_some_and(|&v| v != factory);
                (off(&self.lkg) || off(&self.on_hardware)).then(|| (id.clone(), factory))
            })
            .collect()
    }

    /// Factory values of the cooling knobs whose LKG or hardware value is
    /// slower than factory, which is what an emergency writes back. A value
    /// faster than factory is left alone: cooling more does not hurt.
    pub(crate) fn cooling_to_restore(&self) -> Values {
        self.knobs
            .iter()
            .filter(|(_, (_, spec))| spec.factory_on_overheat)
            .filter_map(|(id, (_, spec))| {
                let factory = *self.factory.get(id)?;
                let slower = |values: &Values| {
                    values
                        .get(id)
                        .is_some_and(|&v| guard::moved_away(spec, factory, v))
                };
                (slower(&self.lkg) || slower(&self.on_hardware)).then(|| (id.clone(), factory))
            })
            .collect()
    }

    /// Before LKG is written to the hardware: a cooling value that is a
    /// recorded failure point is not written again. Factory takes its place
    /// in LKG, on disk too, and the emergency restore that may still be owed
    /// finds nothing left to do once the hardware holds it.
    pub(crate) fn lower_overheated_cooling_in_lkg(&mut self) {
        let mut lowered = Values::new();
        for (id, (_, spec)) in &self.knobs {
            if !spec.factory_on_overheat {
                continue;
            }
            let (Some(&factory), Some(&lkg)) = (self.factory.get(id), self.lkg.get(id)) else {
                continue;
            };
            let failed = self.failures.get(id).map(Vec::as_slice).unwrap_or(&[]);
            if lkg != factory && guard::check_margin(spec, factory, lkg, failed).is_err() {
                lowered.insert(id.clone(), factory);
            }
        }
        self.lower_cooling_in_lkg(lowered);
    }

    /// Puts `lowered`, factory values of cooling knobs, into LKG, in memory
    /// and on disk.
    fn lower_cooling_in_lkg(&mut self, lowered: Values) {
        if lowered.is_empty() {
            return;
        }
        self.lkg.extend(lowered);
        if self.lkg_is_factory() {
            self.clear_lkg_window();
        }
        self.cooling_unsaved = true;
        self.save_cooling_state();
    }

    /// Records, as failure points, the values below factory that cooling
    /// knobs hold on the hardware, in the candidate, or in LKG when LKG was
    /// in effect, and returns them. Call it for a measured overheat, before anything is reverted.
    /// Factory and values beyond it record nothing.
    pub(crate) fn record_overheated_cooling(&mut self) -> BTreeMap<KnobId, Vec<i32>> {
        let mut overheated = BTreeMap::new();
        for (id, (_, spec)) in &self.knobs {
            let (true, Some(&factory)) = (spec.factory_on_overheat, self.factory.get(id)) else {
                continue;
            };
            // LKG counts only when it was in effect: with a candidate on top
            // of it, or when the hardware holds it. A kept value that never
            // reached the hardware (no consent, a retry still pending) is
            // not what overheated it.
            let lkg_in_effect =
                self.candidate.is_some() || self.on_hardware.get(id) == self.lkg.get(id);
            let values: BTreeSet<i32> = [
                Some(&self.on_hardware),
                lkg_in_effect.then_some(&self.lkg),
                self.candidate.as_ref(),
            ]
            .into_iter()
            .flatten()
            .filter_map(|values| values.get(id).copied())
            .filter(|&value| guard::moved_away(spec, factory, value))
            .collect();
            if !values.is_empty() {
                overheated.insert(id.clone(), values.into_iter().collect::<Vec<_>>());
            }
        }
        let known = self.failures.clone();
        for (id, values) in &overheated {
            for &value in values {
                self.add_failures(Values::from([(id.clone(), value)]));
            }
        }
        if self.failures != known {
            self.failures_unsaved = true;
            self.save_cooling_state();
        }
        overheated
    }

    /// Writes factory values to the cooling knobs that are slower than
    /// factory; one that is faster is left as it is. LKG becomes factory, on
    /// disk too, for each knob whose write was verified.
    /// A knob that fails keeps its LKG and does not stop the others; the
    /// failure is recorded once and `cooling_owed` stays set until a later
    /// call succeeds.
    ///
    /// `CoolingRestored` names the knobs written here, and those of
    /// `overheated` (found below factory by this overheat) that a revert has
    /// already put back.
    ///
    /// A measured overheat writes even without risk consent: only stored
    /// factory values can be written that way, and the event says so. An
    /// unreadable temperature does not. In monitor-only mode nothing is
    /// written unless that was entered because a revert failed, as for a
    /// factory reset: otherwise the stored factory values are unknown or
    /// belong to other hardware.
    pub(crate) fn restore_cooling(
        &mut self,
        emergency: CoolingEmergency,
        overheated: &BTreeMap<KnobId, Vec<i32>>,
    ) {
        if self
            .monitor
            .is_some_and(|r| r != MonitorReason::RevertFailed)
        {
            return;
        }
        let without_consent = self.consent_required;
        let intent = match emergency {
            CoolingEmergency::Overheat => WriteIntent::FactoryReset,
            CoolingEmergency::TemperatureUnreadable if without_consent => return,
            CoolingEmergency::TemperatureUnreadable => WriteIntent::Normal,
        };
        let off_factory = self.cooling_to_restore();
        // Verified back at factory before this call: on the hardware and in
        // LKG.
        let mut back: BTreeSet<KnobId> = overheated
            .keys()
            .filter(|id| {
                !off_factory.contains_key(*id) && self.on_hardware.get(*id) == self.factory.get(*id)
            })
            .cloned()
            .collect();
        let mut restored = Values::new();
        let mut failures = Vec::new();
        for (id, factory) in off_factory {
            match self.write_one(&id, factory, intent) {
                Ok(()) => {
                    restored.insert(id, factory);
                }
                Err(failure) => failures.push(failure),
            }
        }
        back.extend(restored.keys().cloned());
        let already_recorded = self.cooling_owed.is_some();
        self.cooling_owed = (!failures.is_empty()).then_some(emergency);
        if !restored.is_empty() {
            self.lkg.extend(restored);
            if self.lkg_is_factory() {
                self.clear_lkg_window();
            }
            self.cooling_unsaved = true;
            self.save_cooling_state();
        }
        if !back.is_empty() {
            let knobs: Vec<KnobId> = back.into_iter().collect();
            let consent = if without_consent {
                " without risk consent"
            } else {
                ""
            };
            eprintln!(
                "hwd: URGENT: temperature emergency, factory cooling written{consent}: {}",
                knobs
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            self.log(EventKind::CoolingRestored {
                knobs,
                emergency,
                without_consent,
            });
        }
        if !failures.is_empty() && !already_recorded {
            self.log_mismatches(&failures);
            let message = format!("restoring cooling failed: {}", describe(&failures));
            eprintln!("hwd: URGENT: {message}");
            self.log(EventKind::RevertFailed { message });
        }
    }

    /// Saves what an emergency changed and could not yet put on disk.
    pub(crate) fn save_cooling_state(&mut self) {
        if self.failures_unsaved {
            match self.save_failures() {
                Ok(()) => self.failures_unsaved = false,
                Err(e) => eprintln!("hwd: cannot save {}: {e}", store::FAILURES),
            }
        }
        if self.cooling_unsaved {
            match self.save_lkg(&self.lkg) {
                Ok(()) => self.cooling_unsaved = false,
                Err(e) => eprintln!("hwd: cannot save {}: {e}", store::LKG),
            }
        }
    }

    /// Records every candidate value that moved a knob away from its stable
    /// direction relative to LKG as a failure point (see
    /// [`Hwd::moved_away_from_stable`]), then goes back to LKG. The note is not stored; the caller
    /// keeps its own history. If `failures.json` cannot be saved, the revert
    /// still happens and the save error is returned afterwards, together
    /// with any revert error.
    pub fn mark_candidate_failed(&mut self, _note: String) -> Result<(), ApiError> {
        let Some(candidate) = &self.candidate else {
            return Err(ApiError::NoCandidate);
        };
        let failed: Values = differing(candidate, &self.lkg)
            .into_iter()
            .filter(|(id, value)| {
                let change = OwnChange {
                    value: *value,
                    from: self.lkg.get(id).copied(),
                    dir: None,
                };
                self.moved_away_from_stable(id, &change)
            })
            .collect();
        self.add_failures(failed);
        let saved = self
            .save_failures()
            .map_err(|e| save_error(store::FAILURES, e));
        let reverted = self.revert_to_lkg(RevertReason::MarkedFailed);
        both(reverted, saved)
    }

    /// Persists `self.failures` bound to `self.hardware_id`.
    pub(crate) fn save_failures(&self) -> io::Result<()> {
        let file = FailuresFile {
            hardware_id: self.hardware_id.clone(),
            values: self.failures.clone(),
        };
        self.store.write_json(store::FAILURES, &file)
    }

    /// Whether `change` moved the knob away from its stable direction, the
    /// only kind of move that can be blamed for a crash or a failed test. A
    /// move toward stability cannot plausibly have caused one, and blaming
    /// it would forbid ever going back (a failure at CO 0 would rule out
    /// every undervolt). The direction comes from the exposed knob, else
    /// from the one the candidate marker recorded; with neither, nothing is
    /// blamed, since an inherited or factory value must not become a
    /// failure point. An unknown earlier value counts as away.
    pub(crate) fn moved_away_from_stable(&self, id: &KnobId, change: &OwnChange) -> bool {
        let live = self.knobs.get(id).map(|(_, spec)| spec.stable_direction);
        let Some(direction) = live.or(change.dir) else {
            return false;
        };
        let Some(from) = change.from else {
            return true;
        };
        guard::moved_away_in(direction, from, change.value)
    }

    /// Adds each value to the failure points of its knob, skipping values
    /// already known. Only memory changes; the caller saves the file.
    pub(crate) fn add_failures(&mut self, values: Values) {
        for (id, value) in values {
            let list = self.failures.entry(id).or_default();
            if !list.contains(&value) {
                list.push(value);
            }
        }
    }

    /// Makes factory values the LKG, stops tuning until a goal is set again,
    /// puts factory values on the hardware and drops the candidate. Known
    /// failure points are kept. Every knob is tried even if an earlier one
    /// fails.
    ///
    /// The disk changes first: `lkg.json` and the stop marker are saved
    /// before the hardware is touched, so a crash part-way boots to factory
    /// values with tuning stopped. The candidate marker is removed last,
    /// since until the hardware is written a candidate may still be on it;
    /// it records the LKG the candidate was built on, so a crash anywhere
    /// in between blames only the candidate's own changes. Every error is
    /// reported, in that order.
    ///
    /// In monitor-only mode nothing is done and `MonitorOnly` is returned,
    /// unless that mode was entered because a revert failed: then factory
    /// values are still attempted, and monitor-only mode stays on either way.
    pub fn factory_reset(&mut self) -> Result<(), ApiError> {
        self.reserved_candidate_id = None;
        if self
            .monitor
            .is_some_and(|r| r != MonitorReason::RevertFailed)
        {
            return Err(ApiError::MonitorOnly);
        }
        let factory = self.factory.clone();
        // Values set aside for knobs this run does not offer are dropped on
        // purpose: the file then holds factory only, and the error below says
        // which knobs the reset could not reach.
        let unreached = self.drop_lkg_aside();
        let saved = self
            .save_lkg(&factory)
            .map_err(|e| save_error(store::LKG, e));
        self.lkg = factory.clone();
        self.clear_lkg_window();
        self.reapply_pending = false;
        self.reapply_gen = self.reapply_gen.wrapping_add(1);
        self.factory_reset_id = operation_id();
        let marked = self
            .store
            .write_json(store::STOPPED, &self.factory_reset_id)
            .map_err(|e| save_error(store::STOPPED, e));
        self.stopped = true;

        let failures = self.restore(&factory, WriteIntent::FactoryReset);
        let removed = self.drop_candidate();

        let written = if failures.is_empty() {
            self.log(EventKind::FactoryReset);
            Ok(())
        } else {
            self.log_mismatches(&failures);
            self.monitor = Some(MonitorReason::RevertFailed);
            let message = format!("restoring factory values failed: {}", describe(&failures));
            self.log(EventKind::RevertFailed {
                message: message.clone(),
            });
            Err(ApiError::hardware(message))
        };
        let notice = if unreached.is_empty() {
            Ok(())
        } else {
            let names: Vec<String> = unreached.iter().map(ToString::to_string).collect();
            Err(ApiError::hardware(format!(
                "factory reset done for every knob offered in this run; these knobs are not offered and keep their saved values until the computer is restarted: {}; restart the computer to return them to factory",
                names.join(", ")
            )))
        };
        both(both(both(both(saved, marked), written), removed), notice)
    }

    /// Records user risk consent for [`RISK_TEXT_VERSION`] and immediately
    /// applies boot/resume values if consent was the only barrier preventing
    /// writes.
    pub fn accept_risk(
        &mut self,
        text_version: u32,
        now: Instant,
    ) -> Result<ReapplyOutcome, ApiError> {
        if text_version != RISK_TEXT_VERSION {
            return Err(ApiError::ConsentRequired);
        }
        let accepted_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let file = ConsentFile {
            text_version,
            accepted_at_unix_ms,
        };
        self.store
            .write_json(store::CONSENT, &file)
            .map_err(|e| save_error(store::CONSENT, e))?;
        let was_required = self.consent_required;
        self.consent_required = false;
        if was_required && self.monitor.is_none() && !self.sleeping {
            Ok(self.reapply(now, false))
        } else {
            Ok(ReapplyOutcome::Done)
        }
    }

    /// Saves the candidate marker: the candidate's full `values`, the
    /// LKG `base` they are built on and the stable direction of every
    /// exposed knob among the values. At boot, the values that differ from
    /// `base` are the candidate's own changes, whatever `lkg.json` holds by
    /// then. Whoever changes LKG while a candidate stays active saves the
    /// marker again, before or after `lkg.json`, as suits it.
    fn save_candidate_marker(
        &self,
        base: &Values,
        values: &Values,
        candidate_id: Option<&str>,
    ) -> Result<(), ApiError> {
        let dirs = values
            .keys()
            .filter_map(|id| Some((id.clone(), self.knobs.get(id)?.1.stable_direction)))
            .collect();
        let marker = CandidateFile {
            hardware_id: Some(self.hardware_id.clone()),
            candidate_id: candidate_id.map(str::to_owned),
            base: base.clone(),
            values: values.clone(),
            dirs,
        };
        self.store
            .write_json(store::CANDIDATE, &marker)
            .map_err(|e| save_error(store::CANDIDATE, e))
    }

    /// Checks `changes` against `base` without touching anything and returns
    /// the resulting full set of values. A change is measured from the
    /// candidate value while a candidate is active, otherwise from the value
    /// on the hardware.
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
            let from = if self.candidate.is_some() {
                base.get(&change.knob)
            } else {
                self.on_hardware
                    .get(&change.knob)
                    .or_else(|| base.get(&change.knob))
            };
            let current = from.copied().unwrap_or(factory);
            let lkg = self.lkg.get(&change.knob).copied().unwrap_or(factory);
            guard::check_change(spec, factory, current, lkg, Some(goal), change.value).map_err(
                |rejection| ApiError::KnobRejected {
                    knob: change.knob.clone(),
                    rejection,
                },
            )?;
            // A value at or near one that crashed or errored cannot be
            // applied again, whatever the brain asks for.
            let failed = self
                .failures
                .get(&change.knob)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            guard::check_margin(spec, factory, change.value, failed).map_err(|rejection| {
                ApiError::KnobRejected {
                    knob: change.knob.clone(),
                    rejection,
                }
            })?;
            if spec.above_factory_requires_highest_performance
                && change.value > factory
                && change.value > lkg
                && !self.lkg_is_factory()
                && !self.store.exists(store::LKG_STABLE)
            {
                return Err(ApiError::KnobRejected {
                    knob: change.knob.clone(),
                    rejection: Rejection::LkgNotStable,
                });
            }
            next.insert(change.knob.clone(), change.value);
        }
        // Rules over several knobs at once, on the set the changes add up to.
        let known_factory = self.known_factory();
        for module in &self.modules {
            module
                .check_values(&known_factory, base, &next)
                .map_err(|error| match error {
                    CheckError::Refused { knob, rejection } => {
                        ApiError::KnobRejected { knob, rejection }
                    }
                    CheckError::Hardware(e) => ApiError::hardware(e.to_string()),
                })?;
        }
        Ok(next)
    }

    /// At boot under a goal other than `highest_performance` (or none): lowers
    /// raised limits in LKG to factory, in memory and in `lkg.json`, and
    /// records which knobs moved. Writes nothing to hardware; the boot
    /// write that follows puts every knob on the hardware. Fails only if
    /// the lowered LKG cannot be saved.
    pub(crate) fn lower_raised_lkg_at_boot(&mut self) -> Result<(), ApiError> {
        let raised: Vec<(KnobId, i32)> = self
            .highest_only_factory()
            .into_iter()
            .filter(|(id, factory)| self.lkg.get(id).is_some_and(|v| v > factory))
            .collect();
        if raised.is_empty() {
            return Ok(());
        }
        let mut lkg = self.lkg.clone();
        lkg.extend(raised.iter().cloned());
        self.save_lkg(&lkg).map_err(|e| save_error(store::LKG, e))?;
        self.lkg = lkg;
        self.log(EventKind::LimitsSnappedToFactory {
            knobs: raised.into_iter().map(|(id, _)| id).collect(),
        });
        Ok(())
    }

    /// Each knob that may exceed factory only under `highest_performance`, with
    /// its factory value.
    fn highest_only_factory(&self) -> Vec<(KnobId, i32)> {
        self.knobs
            .iter()
            .filter(|(_, (_, spec))| spec.above_factory_requires_highest_performance)
            .filter_map(|(id, _)| Some((id.clone(), *self.factory.get(id)?)))
            .collect()
    }

    /// Brings knobs that may exceed factory only under `highest_performance`
    /// back to factory wherever they are above it: in LKG, in the candidate or on
    /// the hardware. A knob whose hardware value cannot be read is brought
    /// back too. While a boot or resume retry is pending only LKG (and a
    /// manual candidate) is lowered and saved; the hardware is left to the
    /// retry. An owned trial is reverted to the lowered LKG so it cannot
    /// keep running or be promoted with changed values. A manual candidate
    /// stays active with the lowered LKG as the base of its updated marker.
    /// A hardware failure is carried in the result.
    fn snap_raised_limits(&mut self) -> Result<Snap, ApiError> {
        let limited = self.highest_only_factory();
        let mut target = Values::new();
        for (id, factory) in limited {
            let above = |values: Option<&Values>| {
                values
                    .and_then(|v| v.get(&id))
                    .is_some_and(|&v| v > factory)
            };
            // While a boot or resume retry is pending the hardware is in no
            // state to be read or written: the lowered LKG is saved, and the
            // pending retry writes it.
            let on_hardware_above = !self.monitor_only()
                && !self.reapply_pending
                && self.read(&id).is_none_or(|v| v > factory);
            if above(Some(&self.lkg)) || above(self.candidate.as_ref()) || on_hardware_above {
                target.insert(id, factory);
            }
        }
        if target.is_empty() {
            return Ok(Snap::default());
        }

        let lkg_was_applied = !self.guard_tripped
            && !self.reapply_pending
            && (self.lkg_applied_at.is_some()
                || self.lkg_restart_pending
                || self.store.exists(store::LKG_STABLE));
        let mut lkg = self.lkg.clone();
        lkg.extend(target.clone());
        let lkg_changed = lkg != self.lkg;
        if lkg_changed {
            self.store
                .remove(store::LKG_STABLE)
                .map_err(|e| save_error(store::LKG_STABLE, e))?;
            self.clear_lkg_window();
        }
        self.save_lkg(&lkg).map_err(|e| save_error(store::LKG, e))?;
        self.lkg = lkg;
        let hardware = if self.candidate_id.is_some() {
            self.revert_to_lkg(RevertReason::Requested)
        } else {
            if let Some(mut candidate) = self.candidate.clone() {
                candidate.extend(target.clone());
                // The lowered knobs equal their base, so they are no one's
                // own change in the manual candidate.
                self.save_candidate_marker(&self.lkg, &candidate, None)?;
                self.candidate = Some(candidate);
            }
            if self.monitor_only() || self.reapply_pending {
                Ok(())
            } else {
                self.write_verified(&target)
                    .map_err(|failure| self.recover(failure))
            }
        };
        if lkg_changed
            && lkg_was_applied
            && hardware.is_ok()
            && !self.monitor_only()
            && self.candidate.is_none()
            && !self.lkg_is_factory()
        {
            self.lkg_restart_pending = true;
        }
        Ok(Snap {
            knobs: target.into_keys().collect(),
            hardware,
        })
    }

    /// Reads a knob from its module; `None` if it cannot be read.
    fn read(&mut self, id: &KnobId) -> Option<i32> {
        let (index, _) = self.knobs.get(id)?;
        self.modules[*index].read_knob(id).ok()
    }

    /// Writes `values` in order and stops at the first failure. Used to put
    /// a candidate on the hardware, where stopping early is enough because
    /// the failure is followed by a full restore.
    fn write_verified(&mut self, values: &Values) -> Result<(), WriteFailure> {
        for (id, &value) in values {
            self.write_one(id, value, WriteIntent::Normal)?;
        }
        Ok(())
    }

    /// Writes every value in `values`, carrying on past failures, so that as
    /// many knobs as possible end up restored. Returns every failure.
    pub(crate) fn restore(&mut self, values: &Values, intent: WriteIntent) -> Vec<WriteFailure> {
        values
            .iter()
            .filter_map(|(id, &value)| self.write_one(id, value, intent).err())
            .collect()
    }

    /// Every factory value hwd knows, of offered knobs and of hidden ones.
    fn known_factory(&self) -> Values {
        let mut known = self.factory_hidden.clone();
        known.extend(self.factory.clone());
        known
    }

    /// Writes LKG to every knob, after each module has judged it against
    /// factory. A module that refuses its saved values gets its slowed
    /// cooling knobs back at factory, in LKG too, and the rest is written as
    /// saved. A module that cannot check them gets none of its knobs written
    /// and counts as a failure; the other modules are still written. Every
    /// module is judged before the first write. Returns every failure.
    pub(crate) fn restore_lkg(&mut self) -> Vec<WriteFailure> {
        let known_factory = self.known_factory();
        let mut refused = BTreeSet::new();
        let mut unjudged = BTreeSet::new();
        let mut failures = Vec::new();
        for (index, module) in self.modules.iter().enumerate() {
            match module.check_values(&known_factory, &self.factory, &self.lkg) {
                Ok(()) => {}
                Err(CheckError::Refused { knob, rejection }) => {
                    eprintln!("hwd: saved values refused at {knob}: {rejection:?}");
                    refused.insert(index);
                }
                Err(CheckError::Hardware(e)) => {
                    let message = format!("saved values not written: {e}");
                    unjudged.insert(index);
                    failures.push(match e {
                        HwError::NotReady(_) => WriteFailure::NotReady(message),
                        _ => WriteFailure::Hardware(message),
                    });
                }
            }
        }
        // Factory is never slower than itself, so what is left needs no
        // second check.
        let mut lowered = Values::new();
        let mut was = Vec::new();
        for (id, (index, spec)) in &self.knobs {
            if !refused.contains(index) || !spec.factory_on_overheat {
                continue;
            }
            let (Some(&factory), Some(&lkg)) = (self.factory.get(id), self.lkg.get(id)) else {
                continue;
            };
            if guard::moved_away(spec, factory, lkg) {
                lowered.insert(id.clone(), factory);
                was.push((id.clone(), lkg));
            }
        }
        for (knob, lkg) in was {
            self.log(EventKind::LkgOutOfRange { knob, lkg });
        }
        self.lower_cooling_in_lkg(lowered);
        let mut judged = self.lkg.clone();
        judged.retain(|id, _| {
            self.knobs
                .get(id)
                .is_none_or(|(index, _)| !unjudged.contains(index))
        });
        failures.extend(self.restore(&judged, WriteIntent::Normal));
        failures
    }

    /// Writes one knob and reads it back if the knob supports that. Keeps
    /// `on_hardware` up to date with what the hardware reports.
    pub(crate) fn write_one(
        &mut self,
        id: &KnobId,
        value: i32,
        intent: WriteIntent,
    ) -> Result<(), WriteFailure> {
        let Some((index, spec)) = self.knobs.get(id) else {
            return Err(WriteFailure::Hardware(format!("unknown knob {id}")));
        };
        let (index, readback) = (*index, spec.readback);
        let real_hardware = self.modules[index].real_hardware();
        if self.consent_required {
            match intent {
                WriteIntent::Normal => {
                    return Err(WriteFailure::Hardware(
                        "risk consent required before writing to real hardware".into(),
                    ));
                }
                WriteIntent::FactoryReset => {
                    if self.factory.get(id) != Some(&value) {
                        return Err(WriteFailure::Hardware(format!(
                            "cannot write non-factory value {value} to {id} without risk consent"
                        )));
                    }
                }
            }
        }
        if real_hardware
            && !self.boot_written_this_boot
            && let Err(e) = self.write_boot_marker()
        {
            return Err(WriteFailure::Hardware(format!(
                "cannot save {}: {e}",
                store::BOOT
            )));
        }
        let module = &mut self.modules[index];
        if let Err(e) = module.write_knob(id, value) {
            // The value on the hardware may have changed anyway; take what a
            // read reports, if the knob can still be read.
            if let Ok(read) = module.read_knob(id) {
                self.on_hardware.insert(id.clone(), read);
            }
            return Err(match e {
                HwError::NotReady(_) => WriteFailure::NotReady(format!("writing {id}: {e}")),
                HwError::ReadbackMismatch { wrote, read } => WriteFailure::Mismatch {
                    knob: id.clone(),
                    wrote,
                    read,
                },
                other => WriteFailure::Hardware(format!("writing {id}: {other}")),
            });
        }
        if !readback {
            self.on_hardware.insert(id.clone(), value);
            return Ok(());
        }
        let read = module.read_knob(id).map_err(|e| match e {
            HwError::NotReady(_) => WriteFailure::NotReady(format!("reading {id}: {e}")),
            other => WriteFailure::Hardware(format!("reading {id}: {other}")),
        })?;
        self.on_hardware.insert(id.clone(), read);
        if read != value {
            return Err(WriteFailure::Mismatch {
                knob: id.clone(),
                wrote: value,
                read,
            });
        }
        Ok(())
    }

    /// After a candidate write did not take effect: records a mismatch,
    /// takes the hardware back to LKG (factory while the boot-loop guard is
    /// tripped) and, if a candidate was active,
    /// records why it was dropped. Returns the error for the caller; if the
    /// restore also had problems, they are added to the message.
    fn recover(&mut self, failure: WriteFailure) -> ApiError {
        self.log_mismatches(std::slice::from_ref(&failure));
        let had_candidate = self.candidate.is_some();
        let fell_back = self.fall_back();
        if had_candidate {
            self.log(EventKind::CandidateReverted {
                reason: failure.revert_reason(),
            });
        }
        match fell_back {
            Ok(()) => failure.into_api(),
            Err(e) => ApiError::hardware(format!("{failure}; {e}")),
        }
    }

    /// Writes LKG to every knob. If any knob fails, writes factory to every
    /// knob. The candidate is dropped in every case.
    ///
    /// - Boot-loop guard tripped: LKG is the setting that kept crashing, so
    ///   it is never written; see [`Hwd::restore_factory_while_tripped`].
    /// - A module refuses its saved values, or cannot check them: see
    ///   [`Hwd::restore_lkg`]. The latter counts as LKG not restored.
    /// - LKG restored: `Ok`. If LKG differs from factory, its stability
    ///   window restarts at the next `tick`.
    /// - Factory restored instead: LKG becomes factory (on disk too), since
    ///   that is what the hardware now holds, and `RevertFailed` records it.
    /// - Factory failed too: hwd stops writing to hardware (monitor-only),
    ///   LKG no longer counts as applied, and `RevertFailed` records it.
    ///
    /// If the candidate marker cannot be removed either, both errors are
    /// returned.
    fn fall_back(&mut self) -> Result<(), ApiError> {
        let restored = if self.guard_tripped {
            self.restore_factory_while_tripped("restoring factory values")
        } else {
            self.lower_overheated_cooling_in_lkg();
            let to_lkg = self.restore_lkg();
            if to_lkg.is_empty() {
                // LKG is on the hardware again; core has no clock here, so
                // the next tick starts its stability window.
                self.clear_lkg_window();
                self.lkg_restart_pending = !self.lkg_is_factory();
                Ok(())
            } else {
                self.fall_back_to_factory(&to_lkg)
            }
        };
        let removed = self.drop_candidate();
        both(restored, removed)
    }

    /// Writes factory values to every knob while the boot-loop guard is
    /// tripped, the only values hwd writes then. LKG is left as it is, on
    /// disk too, until the guard is acknowledged, and never counts as
    /// applied. If any knob fails, hwd stops writing to hardware
    /// (monitor-only) and `RevertFailed` records it, the message starting
    /// with `what`.
    pub(crate) fn restore_factory_while_tripped(&mut self, what: &str) -> Result<(), ApiError> {
        let factory = self.factory.clone();
        let failures = self.restore(&factory, WriteIntent::Normal);
        self.clear_lkg_window();
        if failures.is_empty() {
            return Ok(());
        }
        Err(self.fail_tripped_factory_restore(what, &failures))
    }

    pub(crate) fn fail_tripped_factory_restore(
        &mut self,
        what: &str,
        failures: &[WriteFailure],
    ) -> ApiError {
        self.log_mismatches(failures);
        self.monitor = Some(MonitorReason::RevertFailed);
        let message = format!("{what} failed: {}", describe(failures));
        self.log(EventKind::RevertFailed {
            message: message.clone(),
        });
        ApiError::hardware(message)
    }

    /// Second step of [`Hwd::fall_back`], after restoring LKG failed.
    pub(crate) fn fall_back_to_factory(&mut self, to_lkg: &[WriteFailure]) -> Result<(), ApiError> {
        self.log_mismatches(to_lkg);
        let factory = self.factory.clone();
        let to_factory = self.restore(&factory, WriteIntent::Normal);
        if to_factory.is_empty() {
            let mut message = format!(
                "restoring last-known-good failed: {}; factory values applied",
                describe(to_lkg)
            );
            self.lkg = factory;
            self.clear_lkg_window();
            self.log(EventKind::RevertFailed {
                message: message.clone(),
            });
            if let Err(e) = self.save_lkg(&self.lkg) {
                message.push_str(&format!("; cannot save {}: {e}", store::LKG));
            }
            return Err(ApiError::hardware(message));
        }

        self.log_mismatches(&to_factory);
        self.monitor = Some(MonitorReason::RevertFailed);
        // The hardware holds neither LKG nor factory, so LKG must never be
        // marked stable from here on.
        self.clear_lkg_window();
        let message = format!(
            "restoring last-known-good failed: {}; restoring factory failed: {}",
            describe(to_lkg),
            describe(&to_factory)
        );
        self.log(EventKind::RevertFailed {
            message: message.clone(),
        });
        Err(ApiError::hardware(message))
    }

    /// Records a `ReadbackMismatch` event for every mismatch in `failures`.
    pub(crate) fn log_mismatches(&mut self, failures: &[WriteFailure]) {
        for failure in failures {
            if let WriteFailure::Mismatch { knob, wrote, read } = failure {
                self.log(EventKind::ReadbackMismatch {
                    knob: knob.clone(),
                    wrote: *wrote,
                    read: *read,
                });
            }
        }
    }

    /// Forgets the candidate and deletes its marker. The candidate is
    /// forgotten even if the marker cannot be deleted; that error is
    /// returned.
    fn drop_candidate(&mut self) -> Result<(), ApiError> {
        self.candidate_id = None;
        self.candidate = None;
        self.left_candidate = None;
        self.store
            .remove(store::CANDIDATE)
            .map_err(|e| ApiError::hardware(format!("cannot remove {}: {e}", store::CANDIDATE)))
    }

    /// Appends an event. A failure to record it never stops the operation.
    pub(crate) fn log(&mut self, kind: EventKind) {
        if let Err(e) = self.events.push(kind) {
            eprintln!("hwd: cannot record event: {e}");
        }
    }

    /// Whether `id` belongs to a `real_hardware()` module.
    #[cfg(test)]
    pub(crate) fn is_real_knob(&self, id: &KnobId) -> bool {
        self.knobs
            .get(id)
            .is_some_and(|(idx, _)| self.modules[*idx].real_hardware())
    }

    /// All exposed knob ids belonging to `real_hardware()` modules.
    pub(crate) fn real_knob_ids(&self) -> Vec<KnobId> {
        self.knobs
            .iter()
            .filter(|(_, (idx, _))| self.modules[*idx].real_hardware())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Persists `boot.json` to `state_dir` (must succeed) and `runtime_dir`
    /// (best effort with warning to stderr).
    pub(crate) fn write_boot_marker(&mut self) -> io::Result<()> {
        let file = BootFile {
            boot_id: self.boot_id.clone().unwrap_or_default(),
            values: self.boot_values.clone(),
        };
        self.store.write_json(store::BOOT, &file)?;
        self.boot_written_this_boot = true;
        self.write_runtime_boot_marker(&file);
        Ok(())
    }

    /// Writes `boot.json` to `runtime_dir`, logging a warning on failure.
    pub(crate) fn write_runtime_boot_marker(&self, file: &BootFile) {
        let path = self.cfg.runtime_dir.join(store::BOOT);
        let res = fs::create_dir_all(&self.cfg.runtime_dir).and_then(|()| {
            let bytes = serde_json::to_vec_pretty(file)?;
            store::atomic_write(&path, &bytes)
        });
        if let Err(e) = res {
            eprintln!("hwd: cannot write {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use aituner_hw_api::{HwError, HwModule};
    use aituner_hw_sim::{SimConfig, SimHandle, build};
    use aituner_schema::{
        ApiError, Direction, EventKind, Goal, KnobChange, KnobId, KnobSpec, KnobState, Rejection,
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

    fn file_marker(dir: &TempDir) -> CandidateFile {
        match state_store(dir).read_json(store::CANDIDATE) {
            ReadOutcome::Ok(v) => v,
            other => panic!("candidate.pending not readable: {other:?}"),
        }
    }

    /// The marker names the stable direction of every knob it holds values
    /// for, as the exposed knobs state it.
    fn assert_marker_dirs(h: &Hwd, dir: &TempDir) {
        let marker = file_marker(dir);
        assert_eq!(marker.dirs.len(), marker.values.len());
        for id in marker.values.keys() {
            assert_eq!(
                marker.dirs[id],
                knob(h, id.as_str()).spec.stable_direction,
                "{id}"
            );
        }
    }

    /// The candidate values saved in the marker.
    fn file_candidate(dir: &TempDir) -> BTreeMap<KnobId, i32> {
        file_marker(dir).values
    }

    fn file_failures(dir: &TempDir) -> BTreeMap<KnobId, Vec<i32>> {
        match state_store(dir).read_json::<FailuresFile>(store::FAILURES) {
            ReadOutcome::Ok(v) => v.values,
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
    fn climb_needs_stable_lkg() {
        let (mut h, sim, dir) = ready();
        let now = Instant::now();
        h.set_goal(Goal::HighestPerformance).unwrap();
        assert_eq!(h.status().lkg_stable_in_s, None);
        h.apply_candidate(&[ch(BOOST, 50)], now).unwrap();
        h.promote_candidate(now).unwrap();
        assert_eq!(
            h.status_at(now).lkg_stable_in_s,
            Some(h.cfg.boot_loop_window_s)
        );
        let expected = ApiError::KnobRejected {
            knob: k(BOOST),
            rejection: Rejection::LkgNotStable,
        };
        assert_eq!(
            h.check_changes(&h.lkg, Goal::HighestPerformance, &[ch(BOOST, 100)]),
            Err(expected.clone())
        );
        assert_eq!(h.apply_candidate(&[ch(BOOST, 100)], now), Err(expected));
        assert_eq!(sim.value(&k(BOOST)), 50);
        let halfway = now + Duration::from_millis(1500);
        assert_eq!(
            h.status_at(halfway).lkg_stable_in_s,
            Some(h.cfg.boot_loop_window_s - 1)
        );
        assert_eq!(
            h.status_at(now - Duration::from_secs(1)).lkg_stable_in_s,
            Some(h.cfg.boot_loop_window_s)
        );
        assert_eq!(
            h.status_at(now + Duration::from_secs(h.cfg.boot_loop_window_s + 1))
                .lkg_stable_in_s,
            Some(0)
        );
        h.apply_candidate(&[ch(C3, -5)], halfway).unwrap();
        assert_eq!(
            h.status_at(halfway).lkg_stable_in_s,
            Some(h.cfg.boot_loop_window_s)
        );
        h.revert_to_lkg(RevertReason::Requested).unwrap();
        assert_eq!(
            h.status_at(halfway).lkg_stable_in_s,
            Some(h.cfg.boot_loop_window_s)
        );
        state_store(&dir).touch(store::LKG_STABLE).unwrap();
        assert_eq!(h.status_at(halfway).lkg_stable_in_s, None);
        assert_eq!(h.apply_candidate(&[ch(BOOST, 100)], halfway), Ok(()));
    }

    #[test]
    fn status_simulated_modules_are_not_real_hardware() {
        let (mut h, _, _) = ready();
        assert!(!h.status().real_hardware);
        h.lkg.remove(&k(C3));
        assert!(h.lkg_is_factory());
        assert_eq!(h.status().lkg_stable_in_s, None);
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
        // It also records the LKG the candidate was built on.
        let base = file_marker(&dir).base;
        assert_eq!(base.len(), 11);
        assert_eq!(base[&k(C3)], 0);
        assert_marker_dirs(&h, &dir);
        assert_eq!(file_marker(&dir).dirs[&k(C3)], Direction::Increase);
        assert_eq!(file_marker(&dir).dirs[&k(POWER)], Direction::Decrease);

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
    fn candidate_marker_records_hardware_id() {
        let (mut h, _sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        let marker = file_marker(&dir);
        assert_eq!(marker.hardware_id.as_deref(), Some("sim-cpu:8c+sim-gpu"));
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
    fn above_factory_requires_proven_step_from_lkg() {
        let (mut h, _sim, _dir) = rig(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch(BOOST, 50)], now).unwrap();
        // Stacking another 50 MHz on top of an unpromoted candidate exceeds
        // max_delta_per_change above LKG (0).
        assert_eq!(
            h.apply_candidate(&[ch(BOOST, 100)], now),
            Err(ApiError::KnobRejected {
                knob: k(BOOST),
                rejection: Rejection::StepNotProven { lkg: 0, max: 50 },
            })
        );
        h.promote_candidate(now).unwrap();
        let stable = now + Duration::from_secs(h.cfg.boot_loop_window_s);
        h.tick(stable);
        assert_eq!(h.apply_candidate(&[ch(BOOST, 100)], stable), Ok(()));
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
    fn marker_base_is_the_lkg_the_candidate_was_built_on() {
        let (mut h, _sim, dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch("cpu.co.core4", -3)], now).unwrap();
        // A second apply keeps the same base and adds to the values.
        h.apply_candidate(&[ch("cpu.co.core5", -2)], now).unwrap();
        let marker = file_marker(&dir);
        assert_eq!(marker.base, file_lkg(&dir));
        assert_eq!(marker.base[&k(C3)], -5);
        assert_eq!(marker.base[&k("cpu.co.core4")], 0);
        assert_eq!(marker.values[&k(C3)], -5);
        assert_eq!(marker.values[&k("cpu.co.core4")], -3);
        assert_eq!(marker.values[&k("cpu.co.core5")], -2);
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

        // A value inside the margin of the failure is refused when it is
        // applied: no candidate, nothing on the hardware, a rejection event.
        let err = ApiError::KnobRejected {
            knob: k(C3),
            rejection: Rejection::MarginTooSmall {
                failed_at: -10,
                min_margin_steps: 3,
            },
        };
        assert_eq!(h.apply_candidate(&[ch(C3, -8)], now), Err(err.clone()));
        assert_eq!(last_kind(&h), EventKind::ChangeRejected { error: err });
        assert!(!h.status().candidate_active);
        assert!(!candidate_marker(&dir));
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(knob(&h, C3).lkg, -5);

        h.apply_candidate(&[ch(C3, -7)], now).unwrap();
        assert_eq!(h.promote_candidate(now), Ok(()));
        assert_eq!(file_lkg(&dir)[&k(C3)], -7);
    }

    #[test]
    fn apply_rejects_value_inside_failure_margin() {
        let (mut h, _sim, dir) = ready();
        let now = Instant::now();
        for value in [-5, -10, -15] {
            h.apply_candidate(&[ch(C3, value)], now).unwrap();
            h.promote_candidate(now).unwrap();
        }
        assert_eq!(knob(&h, C3).lkg, -15);
        h.apply_candidate(&[ch(C3, -20)], now).unwrap();
        h.mark_candidate_failed("froze".into()).unwrap();

        let seq = h.status().last_event_seq;
        let err = ApiError::KnobRejected {
            knob: k(C3),
            rejection: Rejection::MarginTooSmall {
                failed_at: -20,
                min_margin_steps: 3,
            },
        };
        assert_eq!(h.apply_candidate(&[ch(C3, -18)], now), Err(err.clone()));
        let new: Vec<_> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
        assert_eq!(new, vec![EventKind::ChangeRejected { error: err }]);
        assert!(!h.status().candidate_active);
        assert!(!candidate_marker(&dir));
    }

    #[test]
    fn mark_failed_records_only_moves_away_from_stable() {
        let (mut h, _sim, dir) = ready();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        // Core 3 goes back up to factory (toward stable), core 4 goes down.
        h.apply_candidate(&[ch(C3, 0), ch("cpu.co.core4", -5)], now)
            .unwrap();
        h.mark_candidate_failed(String::new()).unwrap();
        assert_eq!(
            file_failures(&dir),
            BTreeMap::from([(k("cpu.co.core4"), vec![-5])])
        );
    }

    #[test]
    fn mark_failed_records_a_raised_power_limit() {
        let (mut h, _sim, dir) = rig(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&[ch(POWER, 260)], now).unwrap();
        h.promote_candidate(now).unwrap();
        // Lowering is toward stable and raising is away from it.
        h.apply_candidate(&[ch(POWER, 250)], now).unwrap();
        h.mark_candidate_failed(String::new()).unwrap();
        assert!(file_failures(&dir).is_empty());
        h.apply_candidate(&[ch(POWER, 270)], now).unwrap();
        h.mark_candidate_failed(String::new()).unwrap();
        assert_eq!(file_failures(&dir), BTreeMap::from([(k(POWER), vec![270])]));
        // The record bars the values near it, never the way back to factory.
        assert_eq!(
            h.apply_candidate(&[ch(POWER, 275)], now),
            Err(ApiError::KnobRejected {
                knob: k(POWER),
                rejection: Rejection::MarginTooSmall {
                    failed_at: 270,
                    min_margin_steps: 1,
                },
            })
        );
        h.apply_candidate(&[ch(POWER, 200)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(POWER, 285)], now).unwrap();
        h.promote_candidate(now).unwrap();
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
        // The known failure value cannot be applied again.
        let err = ApiError::KnobRejected {
            knob: k(C3),
            rejection: Rejection::MarginTooSmall {
                failed_at: -5,
                min_margin_steps: 3,
            },
        };
        assert_eq!(h.apply_candidate(&[ch(C3, -5)], now), Err(err));
        assert!(!h.status().candidate_active);
        // Adding a known value again records it only once.
        h.add_failures(Values::from([(k(C3), -5)]));
        assert_eq!(h.failures, BTreeMap::from([(k(C3), vec![-5])]));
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
        assert!(state_dir(&dir).join(store::STOPPED).exists());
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
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch(BOOST, 25)], now).unwrap();
        h.promote_candidate(now).unwrap();
        let stable = now + Duration::from_secs(h.cfg.boot_loop_window_s);
        h.tick(stable);
        h.apply_candidate(&[ch(BOOST, 50)], stable).unwrap();
        assert_eq!(sim.value(&k(BOOST)), 50);

        let seq = h.status().last_event_seq;
        assert_eq!(h.set_goal(Goal::CoolQuiet), Ok(()));
        assert_eq!(sim.value(&k(BOOST)), 0);
        assert_eq!(knob(&h, BOOST).lkg, 0);
        assert_eq!(file_lkg(&dir)[&k(BOOST)], 0);
        assert!(h.status().candidate_active);
        assert_eq!(file_candidate(&dir)[&k(BOOST)], 0);
        // The marker's base is the lowered LKG, so no lowered value counts as
        // the candidate's own change.
        assert_eq!(file_marker(&dir).base, file_lkg(&dir));
        assert_eq!(file_marker(&dir).base[&k(BOOST)], 0);
        assert_marker_dirs(&h, &dir);
        assert_eq!(knob(&h, BOOST).current, 0);
        assert_eq!(knob(&h, BOOST).effective_max, 0);
        let new: Vec<_> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
        assert_eq!(
            new,
            vec![
                EventKind::GoalChanged {
                    from: Some(Goal::HighestPerformance),
                    to: Goal::CoolQuiet
                },
                EventKind::LimitsSnappedToFactory {
                    knobs: vec![k(BOOST)]
                },
            ]
        );
        assert_eq!(
            state_store(&dir).read_json::<Goal>(store::GOAL),
            ReadOutcome::Ok(Goal::CoolQuiet)
        );
    }

    #[test]
    fn goal_switch_restores_remaining_owned_candidate_changes() {
        use crate::server::handle;
        use aituner_schema::{Request, Response};

        let (mut h, sim, dir) = rig(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch(BOOST, 25), ch(C3, -5)], now)
            .unwrap();
        h.promote_candidate(now).unwrap();
        h.tick(now + Duration::from_secs(h.cfg.boot_loop_window_s));

        let Response::CandidateReserved { candidate_id } =
            handle(&mut h, Request::ReserveCandidate).unwrap()
        else {
            panic!("expected a reservation")
        };
        let expected = h
            .knobs()
            .iter()
            .map(aituner_schema::knob::GuardKnob::from)
            .collect();
        handle(
            &mut h,
            Request::ApplyOwnedCandidateIfUnchanged {
                candidate_id: candidate_id.clone(),
                changes: vec![ch(BOOST, 50), ch(C3, -10)],
                expected,
            },
        )
        .unwrap();
        assert_eq!(sim.value(&k(C3)), -10);

        handle(
            &mut h,
            Request::SetGoal {
                goal: Goal::CoolQuiet,
            },
        )
        .unwrap();
        assert_eq!(
            handle(&mut h, Request::PromoteOwnedCandidate { candidate_id }),
            Err(ApiError::StateChanged)
        );
        assert_eq!(sim.value(&k(BOOST)), 0);
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(!h.status().candidate_active);
        assert!(!state_store(&dir).exists(store::CANDIDATE));
    }

    #[test]
    fn goal_snap_invalidates_stability_for_remaining_nonfactory_lkg() {
        let (mut h, _sim, dir) = rig(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch(BOOST, 25), ch(C3, -5)], now)
            .unwrap();
        h.promote_candidate(now).unwrap();
        h.tick(now + Duration::from_secs(h.cfg.boot_loop_window_s));
        assert!(state_store(&dir).exists(store::LKG_STABLE));
        h.set_goal(Goal::CoolQuiet).unwrap();
        assert!(!state_store(&dir).exists(store::LKG_STABLE));
        assert_eq!(h.lkg_applied_at(), None);
        assert!(h.lkg_restart_pending);
        h.set_goal(Goal::HighestPerformance).unwrap();
        assert_eq!(
            h.apply_candidate(&[ch(BOOST, 25)], now),
            Err(ApiError::KnobRejected {
                knob: k(BOOST),
                rejection: Rejection::LkgNotStable,
            })
        );
        let restart = now + Duration::from_secs(h.cfg.boot_loop_window_s + 1);
        h.tick(restart);
        assert_eq!(h.lkg_applied_at(), Some(restart));
        h.tick(restart + Duration::from_secs(h.cfg.boot_loop_window_s));
        assert!(state_store(&dir).exists(store::LKG_STABLE));
        assert_eq!(h.apply_candidate(&[ch(BOOST, 25)], restart), Ok(()));
    }

    #[test]
    fn goal_snap_refuses_when_stable_marker_cannot_be_removed() {
        let (mut h, sim, dir) = rig(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch(BOOST, 25), ch(C3, -5)], now)
            .unwrap();
        h.promote_candidate(now).unwrap();
        let marker = state_dir(&dir).join(store::LKG_STABLE);
        fs::create_dir(&marker).unwrap();
        assert!(h.set_goal(Goal::CoolQuiet).is_err());
        assert_eq!(knob(&h, BOOST).lkg, 25);
        assert_eq!(sim.value(&k(BOOST)), 25);
        assert_eq!(h.status().goal, Some(Goal::HighestPerformance));
    }

    #[test]
    fn goal_snap_save_failure_cannot_reuse_old_stability() {
        let (mut h, _sim, dir) = rig(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch(BOOST, 25), ch(C3, -5)], now)
            .unwrap();
        h.promote_candidate(now).unwrap();
        h.tick(now + Duration::from_secs(h.cfg.boot_loop_window_s));
        assert!(state_store(&dir).exists(store::LKG_STABLE));
        fs::create_dir(state_dir(&dir).join("lkg.json.tmp")).unwrap();
        assert!(h.set_goal(Goal::CoolQuiet).is_err());
        assert!(!state_store(&dir).exists(store::LKG_STABLE));
        assert_eq!(knob(&h, BOOST).lkg, 25);
        assert_eq!(h.lkg_applied_at(), None);
        assert_eq!(
            h.apply_candidate(&[ch(BOOST, 50)], now),
            Err(ApiError::KnobRejected {
                knob: k(BOOST),
                rejection: Rejection::LkgNotStable,
            })
        );
    }

    #[test]
    fn goal_switch_without_raised_limits_snaps_nothing() {
        let (mut h, _sim, _dir) = rig(SimConfig::default());
        h.set_goal(Goal::HighestPerformance).unwrap();
        let seq = h.status().last_event_seq;
        h.set_goal(Goal::CoolQuiet).unwrap();
        let new: Vec<_> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
        assert_eq!(
            new,
            vec![EventKind::GoalChanged {
                from: Some(Goal::HighestPerformance),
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
        assert_eq!(knob(&h, BOOST).effective_max, 0);
        h.set_goal(Goal::HighestPerformance).unwrap();
        assert_eq!(knob(&h, POWER).effective_max, 285);
        assert_eq!(knob(&h, BOOST).effective_max, 200);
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
        // Nothing can be reset, so the reset is refused rather than reported
        // as done.
        assert_eq!(h.factory_reset(), Err(ApiError::MonitorOnly));
        assert!(!h.status().stopped);
        assert!(!state_dir(&dir).join(store::LKG).exists());
        assert!(!state_dir(&dir).join(store::STOPPED).exists());
        assert!(h.events_since(0).is_empty());
        assert!(!h.telemetry().is_empty());
    }

    /// Wraps a module and reports it as not writable while still listing
    /// its knobs.
    struct NotWritable(Box<dyn HwModule>);

    impl HwModule for NotWritable {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn hardware_id(&self) -> String {
            self.0.hardware_id()
        }
        fn real_hardware(&self) -> bool {
            self.0.real_hardware()
        }
        fn writable(&self) -> bool {
            false
        }
        fn knobs(&self) -> Vec<KnobSpec> {
            self.0.knobs()
        }
        fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
            self.0.read_knob(id)
        }
        fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
            self.0.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.0.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.0.thermal_limits()
        }
    }

    #[test]
    fn module_that_is_not_writable_contributes_no_knobs() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, sim) = build(&SimConfig::default());
        assert!(!modules[0].knobs().is_empty());
        let modules: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|m| Box::new(NotWritable(m)) as Box<dyn HwModule>)
            .collect();
        let cfg = test_cfg(&dir);
        let store = Store::open(&cfg.state_dir).unwrap();
        let mut h = Hwd::for_test(modules, store, cfg);
        assert!(h.status().monitor_only);
        assert!(h.knobs().is_empty());
        assert_eq!(h.status().hardware_id, "sim-cpu:8c+sim-gpu");
        h.set_goal(Goal::CoolPerformance).unwrap();
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::MonitorOnly)
        );
        assert_eq!(sim.value(&k(C3)), 0);
    }

    #[test]
    fn factory_reset_marks_stopped_on_disk_until_goal() {
        let (mut h, _sim, dir) = ready();
        h.factory_reset().unwrap();
        assert!(state_dir(&dir).join(store::STOPPED).exists());
        h.set_goal(Goal::CoolQuiet).unwrap();
        assert!(!h.status().stopped);
        assert!(!state_dir(&dir).join(store::STOPPED).exists());
    }

    #[test]
    fn stopped_kept_when_its_marker_cannot_be_removed() {
        let (mut h, _sim, dir) = ready();
        h.factory_reset().unwrap();
        // A non-empty directory in place of the marker cannot be removed.
        let marker = state_dir(&dir).join(store::STOPPED);
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("x"), "").unwrap();
        let message = hardware_message(h.set_goal(Goal::CoolQuiet));
        assert!(message.contains(store::STOPPED), "{message}");
        assert_eq!(h.status().goal, Some(Goal::CoolQuiet));
        assert!(h.status().stopped);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::Stopped)
        );
    }

    #[test]
    fn factory_reset_reports_save_and_hardware_errors_together() {
        let (mut h, sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        fs::create_dir(state_dir(&dir).join("lkg.json.tmp")).unwrap();
        sim.set_fail_writes(true);
        let message = hardware_message(h.factory_reset());
        assert!(message.contains(store::LKG), "{message}");
        assert!(message.contains(C3), "{message}");
        assert!(h.status().stopped);
    }

    #[test]
    fn mark_failed_reports_save_and_revert_errors_together() {
        let (mut h, sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        fs::create_dir(state_dir(&dir).join("failures.json.tmp")).unwrap();
        sim.set_fail_writes(true);
        let message = hardware_message(h.mark_candidate_failed("x".into()));
        assert!(message.contains(store::FAILURES), "{message}");
        assert!(message.contains("restoring"), "{message}");
    }

    #[test]
    fn the_answer_to_a_failed_apply_says_whether_anything_was_written() {
        let wrote = |error: ApiError| serde_json::to_value(error).unwrap()["wrote"].clone();
        let (mut h, sim, dir) = ready();
        // The marker cannot be saved, so nothing is written.
        let marker = state_dir(&dir).join(store::CANDIDATE);
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("x"), "").unwrap();
        let refused = h.apply_candidate(&[ch(C3, -5)], Instant::now());
        assert_eq!(wrote(refused.unwrap_err()), false);
        fs::remove_dir_all(&marker).unwrap();
        // Also where putting the kept values back fails as well.
        sim.set_fail_writes(true);
        let failed = h.apply_candidate(&[ch(C3, -5)], Instant::now());
        assert_eq!(wrote(failed.unwrap_err()), true);
    }

    #[test]
    fn revert_reports_restore_and_marker_errors_together() {
        let (mut h, sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        let marker = state_dir(&dir).join(store::CANDIDATE);
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("x"), "").unwrap();
        sim.set_fail_writes(true);
        let message = hardware_message(h.revert_to_lkg(RevertReason::Requested));
        assert!(message.contains("restoring"), "{message}");
        assert!(message.contains(store::CANDIDATE), "{message}");
    }

    #[test]
    fn revert_failure_goes_monitor_only() {
        let (mut h, sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        sim.set_fail_writes(true);
        let result = h.revert_to_lkg(RevertReason::Requested);
        assert!(
            matches!(result, Err(ApiError::Hardware { .. })),
            "{result:?}"
        );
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
        fn real_hardware(&self) -> bool {
            false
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

    /// How a rigged write to one knob value misbehaves.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        /// The write returns an error and changes nothing.
        Fail,
        /// The write returns `Ok` and changes nothing.
        Ignore,
    }

    /// Faults keyed by knob and written value, shared with [`Rigged`].
    #[derive(Clone, Default)]
    struct Faults(Arc<Mutex<Vec<(KnobId, i32, Fault)>>>);

    impl Faults {
        fn add(&self, knob: &str, value: i32, fault: Fault) {
            self.0.lock().unwrap().push((k(knob), value, fault));
        }

        fn clear(&self) {
            self.0.lock().unwrap().clear();
        }

        fn find(&self, knob: &KnobId, value: i32) -> Option<Fault> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .find(|(k, v, _)| k == knob && *v == value)
                .map(|(_, _, f)| *f)
        }
    }

    /// Wraps a simulated module so that writing one value to one knob can
    /// fail or be ignored, which the simulator cannot do per value.
    struct Rigged {
        inner: Box<dyn HwModule>,
        faults: Faults,
    }

    impl HwModule for Rigged {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn hardware_id(&self) -> String {
            self.inner.hardware_id()
        }
        fn real_hardware(&self) -> bool {
            self.inner.real_hardware()
        }
        fn writable(&self) -> bool {
            self.inner.writable()
        }
        fn knobs(&self) -> Vec<KnobSpec> {
            self.inner.knobs()
        }
        fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
            self.inner.read_knob(id)
        }
        fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
            match self.faults.find(id, value) {
                Some(Fault::Fail) => Err(HwError::Device("rigged write failure".into())),
                Some(Fault::Ignore) => Ok(()),
                None => self.inner.write_knob(id, value),
            }
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.inner.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.inner.thermal_limits()
        }
    }

    fn rig_faulty(cfg: SimConfig) -> (Hwd, SimHandle, Faults, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (modules, sim) = build(&cfg);
        let faults = Faults::default();
        let modules: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|inner| {
                Box::new(Rigged {
                    inner,
                    faults: faults.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();
        let hcfg = test_cfg(&dir);
        let store = Store::open(&hcfg.state_dir).unwrap();
        (Hwd::for_test(modules, store, hcfg), sim, faults, dir)
    }

    fn ready_faulty() -> (Hwd, SimHandle, Faults, TempDir) {
        let (mut h, sim, faults, dir) = rig_faulty(SimConfig::default());
        h.set_goal(Goal::CoolPerformance).unwrap();
        (h, sim, faults, dir)
    }

    fn new_kinds(h: &Hwd, seq: u64) -> Vec<EventKind> {
        h.events_since(seq).into_iter().map(|e| e.kind).collect()
    }

    fn hardware_message(result: Result<(), ApiError>) -> String {
        match result {
            Err(ApiError::Hardware { message, .. }) => message,
            other => panic!("expected a hardware error, got {other:?}"),
        }
    }

    #[test]
    fn restore_continues_past_failing_knob() {
        let (mut h, sim, faults, _dir) = rig_faulty(SimConfig::default());
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&[ch(C3, -5), ch(POWER, 270)], Instant::now())
            .unwrap();
        // Only writing 0 to core0 fails; every other knob must be restored.
        faults.add("cpu.co.core0", 0, Fault::Fail);
        hardware_message(h.revert_to_lkg(RevertReason::Thermal));
        assert!(h.status().monitor_only);
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(sim.value(&k(POWER)), 285);
    }

    #[test]
    fn factory_reset_continues_past_failing_knob() {
        let (mut h, sim, faults, _dir) = ready_faulty();
        h.apply_candidate(&[ch(C3, -5), ch("cpu.co.core4", -5)], Instant::now())
            .unwrap();
        faults.add(C3, 0, Fault::Fail);
        let message = hardware_message(h.factory_reset());
        assert!(message.contains(C3), "{message}");
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(sim.value(&k("cpu.co.core4")), 0);
        assert!(h.status().monitor_only);
        assert!(matches!(last_kind(&h), EventKind::RevertFailed { .. }));
    }

    #[test]
    fn factory_reset_after_failed_revert_still_writes() {
        let (mut h, sim, faults, _dir) = ready_faulty();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        faults.add(C3, 0, Fault::Fail);
        hardware_message(h.revert_to_lkg(RevertReason::Requested));
        assert!(h.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), -5);

        // While the knob still fails, the reset reports it.
        hardware_message(h.factory_reset());
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(h.status().monitor_only);

        faults.clear();
        assert_eq!(h.factory_reset(), Ok(()));
        assert_eq!(sim.value(&k(C3)), 0);
        let st = h.status();
        assert!(st.monitor_only && st.stopped);
        assert_eq!(last_kind(&h), EventKind::FactoryReset);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::MonitorOnly)
        );
    }

    #[test]
    fn factory_fallback_after_lkg_write_error_resets_lkg() {
        let (mut h, sim, faults, dir) = ready_faulty();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch("cpu.co.core4", -5)], now).unwrap();
        faults.add(C3, -5, Fault::Fail);

        let seq = h.status().last_event_seq;
        let message = hardware_message(h.revert_to_lkg(RevertReason::Requested));
        assert!(message.contains("factory values applied"), "{message}");
        let new = new_kinds(&h, seq);
        assert_eq!(new.len(), 2, "{new:?}");
        assert!(
            matches!(&new[0], EventKind::RevertFailed { message } if message.contains("factory values applied")),
            "{new:?}"
        );
        assert_eq!(
            new[1],
            EventKind::CandidateReverted {
                reason: RevertReason::Requested
            }
        );

        // Hardware, LKG and lkg.json all hold factory now.
        assert!(!h.status().monitor_only);
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(sim.value(&k("cpu.co.core4")), 0);
        let s = knob(&h, C3);
        assert_eq!((s.lkg, s.current), (0, 0));
        assert_eq!(file_lkg(&dir)[&k(C3)], 0);
        assert_eq!(h.lkg_applied_at(), None);

        // The next change is measured from what the hardware holds.
        assert_eq!(
            h.apply_candidate(&[ch(C3, -10)], now),
            Err(ApiError::KnobRejected {
                knob: k(C3),
                rejection: Rejection::DeltaTooLarge { max: 5 },
            })
        );
        // A promoted LKG holds only values that were on the hardware.
        h.apply_candidate(&[ch("cpu.co.core4", -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        let lkg = file_lkg(&dir);
        assert_eq!((lkg[&k(C3)], lkg[&k("cpu.co.core4")]), (0, -5));
    }

    #[test]
    fn lkg_mismatch_falls_back_to_factory_with_events() {
        let (mut h, sim, faults, dir) = ready_faulty();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(C3, -10)], now).unwrap();
        // Restoring LKG (-5) is silently ignored, so the knob reads -10.
        faults.add(C3, -5, Fault::Ignore);

        let seq = h.status().last_event_seq;
        hardware_message(h.revert_to_lkg(RevertReason::Requested));
        let new = new_kinds(&h, seq);
        assert_eq!(new.len(), 3, "{new:?}");
        assert_eq!(
            new[0],
            EventKind::ReadbackMismatch {
                knob: k(C3),
                wrote: -5,
                read: -10
            }
        );
        assert!(matches!(new[1], EventKind::RevertFailed { .. }), "{new:?}");
        assert_eq!(
            new[2],
            EventKind::CandidateReverted {
                reason: RevertReason::Requested
            }
        );
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(knob(&h, C3).lkg, 0);
        assert_eq!(file_lkg(&dir)[&k(C3)], 0);
        assert!(!h.status().monitor_only);
    }

    #[test]
    fn mark_failed_returns_save_error_after_revert() {
        let (mut h, sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        // A directory where the temporary file must go makes the save fail.
        fs::create_dir(state_dir(&dir).join("failures.json.tmp")).unwrap();
        let message = hardware_message(h.mark_candidate_failed("x".into()));
        assert!(message.contains(store::FAILURES), "{message}");
        assert_eq!(sim.value(&k(C3)), 0);
        assert!(!h.status().candidate_active);
        assert_eq!(
            last_kind(&h),
            EventKind::CandidateReverted {
                reason: RevertReason::MarkedFailed
            }
        );
    }

    #[test]
    fn revert_returns_marker_removal_error() {
        let (mut h, sim, dir) = ready();
        h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
        // A non-empty directory in place of the marker cannot be removed.
        let marker = state_dir(&dir).join(store::CANDIDATE);
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("x"), "").unwrap();
        let message = hardware_message(h.revert_to_lkg(RevertReason::Requested));
        assert!(message.contains(store::CANDIDATE), "{message}");
        assert_eq!(sim.value(&k(C3)), 0);
        assert!(!h.status().candidate_active);
    }

    #[test]
    fn goal_saved_even_if_snap_fails() {
        let (mut h, sim, faults, dir) = rig_faulty(SimConfig::default());
        let now = Instant::now();
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch(BOOST, 50)], now).unwrap();
        h.promote_candidate(now).unwrap();
        faults.add(BOOST, 0, Fault::Fail);

        let seq = h.status().last_event_seq;
        hardware_message(h.set_goal(Goal::CoolQuiet));
        assert_eq!(h.status().goal, Some(Goal::CoolQuiet));
        assert_eq!(
            state_store(&dir).read_json::<Goal>(store::GOAL),
            ReadOutcome::Ok(Goal::CoolQuiet)
        );
        assert_eq!(file_lkg(&dir)[&k(BOOST)], 0);
        assert_eq!(knob(&h, BOOST).lkg, 0);
        // The boost value could not be lowered, so hwd stops writing.
        assert_eq!(sim.value(&k(BOOST)), 50);
        assert!(h.status().monitor_only);
        let new = new_kinds(&h, seq);
        assert!(new.contains(&EventKind::GoalChanged {
            from: Some(Goal::HighestPerformance),
            to: Goal::CoolQuiet
        }));
        assert!(new.contains(&EventKind::LimitsSnappedToFactory {
            knobs: vec![k(BOOST)]
        }));
    }
}
