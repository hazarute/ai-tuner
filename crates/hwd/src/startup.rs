//! Boot of hwd: what goes on the hardware when the daemon starts, crash
//! and boot-loop detection, and an orderly shutdown.
//!
//! A candidate is never applied at boot. hwd applies LKG, or factory values
//! while the boot-loop guard is tripped.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::Instant;

use aituner_hw_api::HwModule;
use aituner_platform::KernelLog;
use aituner_schema::{ApiError, EventKind, Goal, KernelErrorKind, KnobId, RevertReason};
use serde::de::DeserializeOwned;

use crate::config::HwdConfig;
pub use crate::core::ReapplyOutcome;
use crate::core::{
    Hwd, MonitorReason, SetupError, Values, WriteFailure, WriteIntent, describe, differing,
    error_text, operation_id, save_error,
};
use crate::store::{
    self, BootFile, CandidateMarker, FactoryFile, FailuresMarker, GuardFile, KernelScanFile,
    ReadOutcome, Store,
};

/// Why hwd could not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// The state directory could not be used, or the factory values could
    /// not be read from the hardware on first start.
    #[error("startup failed: {0}")]
    Io(#[from] io::Error),
    /// Two modules expose the same knob.
    #[error("knob {0} is exposed by more than one module")]
    DuplicateKnob(KnobId),
}

impl From<SetupError> for StartError {
    fn from(e: SetupError) -> Self {
        match e {
            SetupError::DuplicateKnob(id) => StartError::DuplicateKnob(id),
            SetupError::Io(e) => StartError::Io(e),
            SetupError::ReadKnob { knob, error } => StartError::Io(io::Error::other(format!(
                "cannot read factory value of {knob}: {error}"
            ))),
        }
    }
}

impl Hwd {
    /// Starts hwd on `modules`, using the state directory of `cfg`:
    ///
    /// 1. Builds the hardware id; monitor-only if no knob is writable.
    /// 2. Loads the factory values, reading them from the hardware only on
    ///    first start; they are saved only if some knob is writable. A
    ///    damaged file or different hardware means monitor-only.
    /// 3. Loads LKG, goal, guard state, failure points and whether tuning
    ///    was stopped by a factory reset. Factory and LKG cover exactly the
    ///    knobs the modules expose now: LKG is factory with the saved LKG
    ///    values of those knobs on top. The saved values of other knobs are
    ///    kept aside and saved again with every `lkg.json`.
    /// 4. Notes whether the previous run ended without a clean shutdown.
    /// 5. Records a crashed candidate as failed, counts quick crashes of a
    ///    new LKG and trips the boot-loop guard after two of them. A daemon
    ///    that was killed in this same boot is no crash.
    ///    Then scans the previous boot's kernel log through `kernel_log`
    ///    and records its machine-check and GPU driver errors once per
    ///    previous boot. A failing scan is only logged.
    /// 6. Clears the shutdown and stability markers for this run. Unless
    ///    the goal is `highest_performance`, brings raised limits in LKG back
    ///    to factory and saves it.
    /// 7. Unless monitor-only, writes LKG (factory if the guard is tripped)
    ///    to every knob and verifies it, falling back to factory. LKG is
    ///    judged by the modules first (see [`Hwd::reapply`]).
    /// 8. Starts the heartbeat clock at `now`.
    ///
    /// Every read of a knob at start waits for a device that answers "not
    /// ready": it is asked again for a bounded time (`start_read_retries`,
    /// `start_read_pause_ms`). The wait is spent once per start: after one
    /// knob used it all up, the others get a single try. A knob that still
    /// answers "not ready" does not stop the start. It is not offered in
    /// this run (a line goes to stderr), its value reaches neither
    /// `factory.json` nor `boot.json` and an existing factory entry stays,
    /// and its saved LKG value is kept aside like that of any knob not
    /// offered (event `SavedValuesNotOffered`, named by a factory reset).
    /// With no knob left, hwd runs monitor-only.
    ///
    /// Fails only if the state directory cannot be used, a knob is exposed
    /// twice, a knob cannot be read at start for another reason than "not
    /// ready" (also on a later start, when the values of this boot are read
    /// before the first write), or it cannot be told whether a candidate was
    /// on the hardware; nothing is written to hardware in those cases.
    pub fn start(
        cfg: &HwdConfig,
        modules: Vec<Box<dyn HwModule>>,
        kernel_log: &dyn KernelLog,
        now: Instant,
    ) -> Result<Hwd, StartError> {
        let store = Store::open(&cfg.state_dir)?;
        let mut h = Hwd::assemble(modules, store, cfg.clone(), now)?;
        h.boot_id = kernel_log.boot_id().filter(|id| !id.is_empty());
        let (first_start, saved_factory) = h.load_factory()?;
        let mut bios_lowered = Vec::new();
        if !h.factory_unknown() && h.monitor.is_none() {
            let previous_boot = read_boot_file(&h.store.path(store::BOOT));
            let read_now = h.prepare_boot_values()?;
            bios_lowered = h.apply_bios_lowered_limits(&read_now, previous_boot.as_ref());
        }

        let saved_lkg = h.load::<Values>(store::LKG).unwrap_or_default();
        // A marker in the earlier format holds every knob exposed when it was
        // applied, so it is compared with the saved LKG over all of those
        // knobs.
        let mut plain_base = saved_factory.clone();
        plain_base.extend(saved_lkg.clone());
        h.lkg = h.factory.clone();
        // Saved values of knobs this run does not offer are kept aside and
        // go back into `lkg.json` with every save, so a knob that is missing
        // for one boot keeps its tuned value.
        h.lkg_aside = saved_lkg
            .iter()
            .filter(|(id, _)| !h.knobs.contains_key(*id))
            .map(|(id, &v)| (id.clone(), v))
            .collect();
        h.aside_off_factory = h
            .lkg_aside
            .iter()
            .filter(|(id, v)| saved_factory.get(*id) != Some(*v))
            .map(|(id, _)| id.clone())
            .collect();
        h.lkg.extend(
            saved_lkg
                .iter()
                .filter(|(id, _)| h.knobs.contains_key(*id))
                .map(|(id, &v)| (id.clone(), v)),
        );
        h.goal = h.load::<Goal>(store::GOAL);
        let guard = h.load::<GuardFile>(store::GUARD).unwrap_or_default();
        h.failures = h.load_failures();
        // If the marker cannot be checked, tuning counts as stopped, so a
        // stop is never lost; setting a goal lets tuning continue.
        h.stopped = h.store.try_exists(store::STOPPED).unwrap_or(true);
        let reset_file = if h.stopped {
            store::STOPPED
        } else {
            store::LAST_FACTORY_RESET
        };
        h.factory_reset_id = match fs::read(h.store.path(reset_file)) {
            // A legacy stop is distinct from a daemon never reset.
            Ok(data) if h.stopped && data.is_empty() => "legacy-stop".into(),
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|_| operation_id()),
            Err(e) if !h.stopped && e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(_) => operation_id(),
        };

        // Told whatever the check below makes of it, and stored before the
        // log can say anything: a brain that looks later finds it still.
        let clean = h.store.exists(store::CLEAN);
        h.unclean_start_id = match h.load::<String>(store::UNCLEAN_START) {
            Some(id) if clean => id,
            None if clean && !h.store.exists(store::UNCLEAN_START) => String::new(),
            _ => {
                let id = operation_id();
                h.store.write_json(store::UNCLEAN_START, &id)?;
                id
            }
        };
        let unclean = !first_start && !clean;
        h.check_boot(unclean, guard, &saved_factory, &plain_base)?;
        h.note_run_boot();
        h.record_previous_boot_errors(kernel_log);

        h.store.remove(store::CLEAN)?;
        h.store.remove(store::LKG_STABLE)?;

        if !h.factory_unknown() {
            h.lower_lkg_over_bios_limit(&bios_lowered)?;
            if h.goal != Some(Goal::HighestPerformance) {
                h.lower_raised_lkg_at_boot()
                    .map_err(|e| io::Error::other(e.to_string()))?;
            }
            h.validate_startup_ranges(&saved_lkg, &saved_factory)?;
        }
        if !h.aside_off_factory.is_empty() && !h.factory_unknown() {
            let knobs = h.aside_off_factory.clone();
            eprintln!(
                "hwd: saved values of knobs not offered in this run are kept aside: {}",
                knobs
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            h.log(EventKind::SavedValuesNotOffered { knobs });
        }

        h.read_cooling_hardware();
        let _ = h.reapply(now, false);
        h.last_heartbeat = now;
        Ok(h)
    }

    /// Takes an active candidate back to LKG, then marks the shutdown as
    /// clean. Best effort: the marker is written even if the revert fails,
    /// and failures are only logged. Only where the values that a killed
    /// daemon left on the hardware cannot be written over is it left out: if
    /// the computer goes down with them on, that is a crash of theirs.
    pub fn shutdown(&mut self) {
        if self.candidate.is_some()
            && let Err(e) = self.revert_to_lkg(RevertReason::Shutdown)
        {
            eprintln!("hwd: taking the candidate back at shutdown failed: {e}");
        }
        if self.left_candidate.is_some() {
            self.reapply(Instant::now(), false);
        }
        if self.left_candidate.is_some() {
            eprintln!("hwd: values of a trial are still on: this is no clean shutdown");
            return;
        }
        if let Err(e) = self.store.touch(store::CLEAN) {
            eprintln!("hwd: cannot write {}: {e}", store::CLEAN);
        }
    }

    /// [`Hwd::shutdown`] of a daemon that goes down because a part of it
    /// failed. The next start tells of one that followed no orderly shutdown,
    /// so that whatever made it fail is not taken for one that somebody asked
    /// for. The clean mark is left all the same: the values are off, and the
    /// computer going down later is no crash of any.
    pub fn shutdown_after_failure(&mut self) {
        if let Err(e) = self.store.write_json(store::UNCLEAN_START, &operation_id()) {
            eprintln!("hwd: cannot write {}: {e}", store::UNCLEAN_START);
        }
        self.shutdown();
    }

    /// Called when the computer is about to sleep: takes an active candidate
    /// back to LKG, then refuses candidates until `resume_after_sleep`. A
    /// failing revert is only logged; the candidate is gone either way.
    pub fn prepare_for_sleep(&mut self) {
        if self.candidate.is_some()
            && let Err(e) = self.revert_to_lkg(RevertReason::Sleep)
        {
            eprintln!("hwd: taking the candidate back before sleep failed: {e}");
        }
        self.reapply_pending = false;
        self.reapply_gen = self.reapply_gen.wrapping_add(1);
        self.sleeping = true;
    }

    /// Called when the computer has woken up. The hardware may have lost its
    /// settings, so, in this order:
    ///
    /// 1. A candidate still active is taken back (reason `Sleep`).
    /// 2. The stability window is cleared and the stability marker removed.
    /// 3. If hwd is monitor-only, nothing is written.
    /// 4. Otherwise [`Hwd::reapply`] writes the boot values (factory while the
    ///    boot-loop guard is tripped, else LKG). If every failure is
    ///    `NotReady`, `reapply_pending` stays set and `RetryLater` is returned.
    /// 5. Candidates are accepted again (unless `reapply_pending` is set).
    pub fn resume_after_sleep(&mut self, now: Instant) -> ReapplyOutcome {
        if self.candidate.is_some()
            && let Err(e) = self.revert_to_lkg(RevertReason::Sleep)
        {
            eprintln!("hwd: taking the candidate back after sleep failed: {e}");
        }
        self.clear_lkg_window();
        if let Err(e) = self.store.remove(store::LKG_STABLE) {
            eprintln!("hwd: cannot remove {}: {e}", store::LKG_STABLE);
        }
        self.reapply_gen = self.reapply_gen.wrapping_add(1);
        let outcome = self.reapply(now, false);
        self.sleeping = false;
        outcome
    }

    /// Clears a tripped boot-loop guard. The LKG that crashed twice is
    /// dropped: LKG becomes factory, which is what the hardware holds since
    /// boot.
    pub fn acknowledge_guard(&mut self) -> Result<(), ApiError> {
        if !self.guard_tripped {
            return Err(ApiError::GuardNotTripped);
        }
        let factory = self.factory.clone();
        // The values set aside are the kept ones that kept crashing: they
        // are dropped on purpose, like the rest of LKG.
        let dropped = self.drop_lkg_aside();
        self.save_lkg(&factory)
            .map_err(|e| save_error(store::LKG, e))?;
        drop(dropped);
        self.lkg = factory;
        self.clear_lkg_window();
        self.store
            .write_json(store::GUARD, &GuardFile::default())
            .map_err(|e| save_error(store::GUARD, e))?;
        self.guard_tripped = false;
        self.log(EventKind::GuardAcknowledged);
        Ok(())
    }

    /// Loads the factory values (step 2). Returns whether this is the first
    /// start, when they are read from the hardware and saved, and every
    /// value the file holds, including knobs not exposed now. Never
    /// replaces a saved file, even a damaged one, except one that names no
    /// hardware and holds no value: that file says nothing and counts as
    /// missing.
    fn load_factory(&mut self) -> Result<(bool, Values), StartError> {
        match self.store.read_json::<FactoryFile>(store::FACTORY) {
            ReadOutcome::Missing => self.capture_factory(),
            ReadOutcome::Ok(saved) if saved.hardware_id.is_empty() && saved.values.is_empty() => {
                self.capture_factory()
            }
            ReadOutcome::Corrupt => {
                self.enter_monitor_only(MonitorReason::FactoryCorrupt);
                self.log(EventKind::StateCorrupt {
                    file: store::FACTORY.into(),
                });
                Ok((false, Values::new()))
            }
            ReadOutcome::Ok(saved) if saved.hardware_id != self.hardware_id => {
                // The saved map belongs to other hardware and is not loaded.
                self.enter_monitor_only(MonitorReason::HardwareChanged);
                self.log(EventKind::HardwareChanged {
                    expected: saved.hardware_id,
                    found: self.hardware_id.clone(),
                });
                Ok((false, saved.values))
            }
            ReadOutcome::Ok(mut saved) => {
                // A knob the file does not know (for example from a module
                // that was not writable at first start) has never been
                // written by hwd, so what it holds now is its factory value.
                let missing: Vec<KnobId> = self
                    .knobs
                    .keys()
                    .filter(|id| !saved.values.contains_key(*id))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    let added = self.read_knobs(&missing)?;
                    saved.values.extend(added.clone());
                    self.store.write_json(store::FACTORY, &saved)?;
                    self.on_hardware.extend(added);
                }
                // Entries for knobs no longer exposed stay in the file but
                // are left out here, so no restore touches them.
                let all = saved.values.clone();
                saved.values.retain(|id, _| self.knobs.contains_key(id));
                self.factory = saved.values;
                Ok((false, all))
            }
        }
    }

    /// First start: reads the factory values from the hardware and saves
    /// them. With no knob exposed there is nothing to capture, and nothing
    /// is saved: a file then would name hardware without its knobs (or no
    /// hardware at all) and stand in the way of the first start that has
    /// them.
    fn capture_factory(&mut self) -> Result<(bool, Values), StartError> {
        if !self.real_knob_ids().is_empty() && self.load_valid_boot_file().is_some() {
            self.enter_monitor_only(MonitorReason::RestartNeeded);
            self.log(EventKind::RestartNeeded {
                reason: "factory unknown after a write this boot".into(),
            });
            return Ok((false, Values::new()));
        }
        let values = self.read_hardware()?;
        if !self.knobs.is_empty() {
            let file = FactoryFile {
                hardware_id: self.hardware_id.clone(),
                values: values.clone(),
            };
            self.store.write_json(store::FACTORY, &file)?;
        }
        self.on_hardware = values.clone();
        self.factory = values.clone();
        Ok((true, values))
    }

    /// Whether the factory values are unknown (damaged file, other hardware,
    /// or missing after a write this boot). hwd writes nothing then.
    fn factory_unknown(&self) -> bool {
        matches!(
            self.monitor,
            Some(
                MonitorReason::HardwareChanged
                    | MonitorReason::FactoryCorrupt
                    | MonitorReason::RestartNeeded
            )
        )
    }

    fn load_valid_boot_file(&self) -> Option<LoadedBoot> {
        let boot_id = self.boot_id.as_deref();
        let state_file = if boot_id.is_some() {
            read_boot_file(&self.store.path(store::BOOT))
                .filter(|f| is_valid_boot_file(boot_id, f, false))
        } else {
            None
        };
        let runtime_file = read_boot_file(&self.cfg.runtime_dir.join(store::BOOT))
            .filter(|f| is_valid_boot_file(boot_id, f, true));
        let state_valid = state_file.is_some();
        let runtime_valid = runtime_file.is_some();
        let file = state_file.or(runtime_file)?;
        Some(LoadedBoot {
            file,
            state_valid,
            runtime_valid,
        })
    }

    /// Loads existing `boot.json` values for `real_hardware()` modules or
    /// reads current values from hardware before any write. Returns the knobs
    /// whose boot value this start takes itself, not from `boot.json`.
    fn prepare_boot_values(&mut self) -> Result<BTreeSet<KnobId>, StartError> {
        let real_ids = self.real_knob_ids();
        let mut read_now = BTreeSet::new();
        if real_ids.is_empty() {
            return Ok(read_now);
        }
        if let Some(loaded) = self.load_valid_boot_file() {
            self.boot_written_this_boot = true;
            self.boot_values = loaded.file.values;
            let missing: Vec<KnobId> = real_ids
                .into_iter()
                .filter(|id| !self.boot_values.contains_key(id))
                .collect();
            let added = if missing.is_empty() {
                false
            } else {
                let extra = self.read_knobs(&missing)?;
                read_now.extend(extra.keys().cloned());
                self.boot_values.extend(extra);
                true
            };
            if added || !loaded.state_valid {
                self.write_boot_marker()?;
            } else if !loaded.runtime_valid {
                let file = BootFile {
                    boot_id: self.boot_id.clone().unwrap_or_default(),
                    values: self.boot_values.clone(),
                };
                self.write_runtime_boot_marker(&file);
            }
        } else {
            self.boot_written_this_boot = false;
            let mut values = Values::new();
            let mut to_read = Vec::new();
            for id in real_ids {
                if let Some(&v) = self.on_hardware.get(&id) {
                    values.insert(id, v);
                } else {
                    to_read.push(id);
                }
            }
            if !to_read.is_empty() {
                values.extend(self.read_knobs(&to_read)?);
            }
            read_now.extend(values.keys().cloned());
            self.boot_values = values;
        }
        Ok(read_now)
    }

    /// Learns what the cooling knobs hold now. Without risk consent the boot
    /// write is skipped, and a curve left slow on the hardware must still be
    /// seen. A knob that cannot be read is left out.
    fn read_cooling_hardware(&mut self) {
        let cooling: Vec<KnobId> = self
            .knobs
            .iter()
            .filter(|(_, (_, spec))| spec.factory_on_overheat)
            .map(|(id, _)| id.clone())
            .collect();
        for id in cooling {
            if let Some(value) = self.read_waiting_by_id(&id) {
                self.on_hardware.insert(id, value);
            }
        }
    }

    /// Caps the limits of `real_hardware()` modules, knobs that never exceed
    /// factory or only under `highest_performance`, to `min(stored_factory,
    /// boot_value)` for this run without modifying `factory.json`.
    ///
    /// Returns the capped `highest_performance` knobs whose boot value is in
    /// `read_now` and lower than the previous boot's saved value (or absent
    /// from it): their saved values were proven under the old limit. A later
    /// start of the same boot takes the boot value from `boot.json`, so what
    /// was proven under the new limit since then is kept.
    fn apply_bios_lowered_limits(
        &mut self,
        read_now: &BTreeSet<KnobId>,
        previous_boot: Option<&BootFile>,
    ) -> Vec<KnobId> {
        let mut lowered = Vec::new();
        let mut unproven = Vec::new();
        for (id, (index, spec)) in &self.knobs {
            let limit = spec.never_above_factory || spec.above_factory_requires_highest_performance;
            if !limit || !self.modules[*index].real_hardware() {
                continue;
            }
            let Some(&stored_factory) = self.factory.get(id) else {
                continue;
            };
            let Some(&boot_value) = self.boot_values.get(id) else {
                continue;
            };
            if boot_value < stored_factory {
                lowered.push((id.clone(), stored_factory, boot_value));
                // A knob that never exceeds factory is brought down by the
                // range check of every start.
                let lower_than_previous = previous_boot
                    .and_then(|file| file.values.get(id))
                    .is_none_or(|&prev| boot_value < prev);
                if !spec.never_above_factory && read_now.contains(id) && lower_than_previous {
                    unproven.push(id.clone());
                }
            }
        }
        for (id, stored_factory, boot_value) in lowered {
            self.factory.insert(id.clone(), boot_value);
            self.log(EventKind::BiosLimitLowered {
                knob: id,
                factory: stored_factory,
                now: boot_value,
            });
        }
        unproven
    }

    /// Brings the saved values of `knobs` that are above factory down to it,
    /// in memory and in `lkg.json`, whatever the goal.
    fn lower_lkg_over_bios_limit(&mut self, knobs: &[KnobId]) -> io::Result<()> {
        let above: Vec<(KnobId, i32, i32)> = knobs
            .iter()
            .filter_map(|id| {
                let (&factory, &lkg) = (self.factory.get(id)?, self.lkg.get(id)?);
                (lkg > factory).then(|| (id.clone(), factory, lkg))
            })
            .collect();
        if above.is_empty() {
            return Ok(());
        }
        let mut next_lkg = self.lkg.clone();
        for (id, factory, _) in &above {
            next_lkg.insert(id.clone(), *factory);
        }
        self.save_lkg(&next_lkg)?;
        self.lkg = next_lkg;
        for (id, _, lkg) in above {
            self.log(EventKind::LkgOutOfRange { knob: id, lkg });
        }
        Ok(())
    }

    /// Per-knob factory and LKG range checks at startup, before any hardware
    /// write.
    ///
    /// `saved_lkg` is every value of the saved `lkg.json`: a knob hidden here
    /// keeps its saved value aside. If that value differs from the factory
    /// value stored in `factory.json` (not the one lowered for this boot),
    /// the knob is also listed in `aside_off_factory`, so the event is logged
    /// and a factory reset names it.
    fn validate_startup_ranges(
        &mut self,
        saved_lkg: &Values,
        saved_factory: &Values,
    ) -> Result<(), StartError> {
        let mut bad_factory = Vec::new();
        for (id, (_, spec)) in &self.knobs {
            let Some(&factory) = self.factory.get(id) else {
                continue;
            };
            if factory < spec.safe_min
                || factory > spec.safe_max
                || factory < spec.hw_min
                || factory > spec.hw_max
            {
                let min = spec.safe_min.max(spec.hw_min);
                let max = spec.safe_max.min(spec.hw_max);
                bad_factory.push((id.clone(), factory, min, max));
            }
        }
        for (id, factory, min, max) in bad_factory {
            self.knobs.remove(&id);
            self.factory.remove(&id);
            if let Some(&stored) = saved_factory.get(&id) {
                self.factory_hidden.insert(id.clone(), stored);
            }
            self.lkg.remove(&id);
            if let Some(&saved) = saved_lkg.get(&id) {
                self.lkg_aside.insert(id.clone(), saved);
                if saved_factory.get(&id) != Some(&saved) && !self.aside_off_factory.contains(&id) {
                    self.aside_off_factory.push(id.clone());
                }
            }
            self.on_hardware.remove(&id);
            self.log(EventKind::FactoryOutOfRange {
                knob: id,
                factory,
                min,
                max,
            });
        }
        if self.knobs.is_empty() {
            self.enter_monitor_only(MonitorReason::NoWritableKnob);
            return Ok(());
        }

        let mut bad_lkg = Vec::new();
        for (id, (_, spec)) in &self.knobs {
            let Some(&factory) = self.factory.get(id) else {
                continue;
            };
            let Some(&lkg) = self.lkg.get(id) else {
                continue;
            };
            if lkg == factory {
                continue;
            }
            let off_step = (i64::from(lkg) - i64::from(factory))
                .checked_rem(i64::from(spec.step))
                .is_none_or(|r| r != 0);
            let bounds = crate::guard::effective_bounds(spec, factory, self.goal);
            // A cooling value that overheated is not applied again, even if
            // its restore never reached `lkg.json`.
            let failed = self.failures.get(id).map(Vec::as_slice).unwrap_or(&[]);
            let overheated = spec.factory_on_overheat
                && crate::guard::check_margin(spec, factory, lkg, failed).is_err();
            if overheated
                || lkg < spec.safe_min
                || lkg > spec.safe_max
                || off_step
                || lkg < bounds.min
                || lkg > bounds.max
            {
                bad_lkg.push((id.clone(), factory, lkg));
            }
        }
        if !bad_lkg.is_empty() {
            let mut next_lkg = self.lkg.clone();
            for (id, factory, _) in &bad_lkg {
                next_lkg.insert(id.clone(), *factory);
            }
            self.save_lkg(&next_lkg)?;
            self.lkg = next_lkg;
            for (id, _, lkg) in bad_lkg {
                self.log(EventKind::LkgOutOfRange { knob: id, lkg });
            }
        }
        Ok(())
    }

    /// Loads `failures.json`, supporting both the current hardware-bound format
    /// and the legacy plain-map format. Failures recorded for different hardware
    /// are ignored with `StateForOtherHardware`.
    fn load_failures(&mut self) -> BTreeMap<KnobId, Vec<i32>> {
        match self.load::<FailuresMarker>(store::FAILURES) {
            None => BTreeMap::new(),
            Some(FailuresMarker::Legacy(values)) => values,
            Some(FailuresMarker::Bound(file)) => {
                if file.hardware_id == self.hardware_id {
                    file.values
                } else {
                    self.log(EventKind::StateForOtherHardware {
                        file: store::FAILURES.into(),
                    });
                    BTreeMap::new()
                }
            }
        }
    }

    /// Reads a state file. A missing file gives `None`; a damaged one gives
    /// `None` and a `StateCorrupt` event.
    fn load<T: DeserializeOwned>(&mut self, name: &str) -> Option<T> {
        match self.store.read_json(name) {
            ReadOutcome::Ok(v) => Some(v),
            ReadOutcome::Missing => None,
            ReadOutcome::Corrupt => {
                self.log(EventKind::StateCorrupt { file: name.into() });
                None
            }
        }
    }

    /// Scans the previous boot's kernel log and reports its errors, once per
    /// previous boot. The event is appended before the boot id is saved, so
    /// a failure in between reports the boot once more rather than never.
    /// Nothing here stops the start.
    fn record_previous_boot_errors(&mut self, kernel_log: &dyn KernelLog) {
        let scan = match kernel_log.scan_previous_boot() {
            Ok(Some(scan)) => scan,
            Ok(None) => return,
            Err(e) => {
                eprintln!("hwd: cannot scan the previous boot's kernel log: {e}");
                return;
            }
        };
        let seen = match self.store.read_json::<KernelScanFile>(store::KERNEL_SCAN) {
            ReadOutcome::Ok(file) => Some(file.boot_id),
            ReadOutcome::Missing | ReadOutcome::Corrupt => None,
        };
        if seen.as_deref() == Some(scan.boot_id.as_str()) {
            return;
        }
        if !scan.errors.is_empty() {
            let (mut mce, mut nvidia_xid) = (0u32, 0u32);
            for e in &scan.errors {
                match e.kind {
                    KernelErrorKind::Mce => mce += 1,
                    KernelErrorKind::NvidiaXid { .. } => nvidia_xid += 1,
                }
            }
            self.log(EventKind::KernelErrorsInPreviousBoot {
                mce,
                nvidia_xid,
                samples: scan.errors.iter().take(5).map(|e| e.line.clone()).collect(),
            });
        }
        let file = KernelScanFile {
            boot_id: scan.boot_id,
        };
        if let Err(e) = self.store.write_json(store::KERNEL_SCAN, &file) {
            eprintln!("hwd: cannot write {}: {e}", store::KERNEL_SCAN);
        }
    }

    /// Whether a run of hwd on this hardware began in the present boot, so
    /// that the computer did not crash since. A boot that cannot be told may
    /// be another one.
    fn ran_in_this_boot(&self) -> bool {
        let ReadOutcome::Ok(then) = self.store.read_json::<String>(store::RUN_BOOT) else {
            return false;
        };
        self.boot_id.as_ref() == Some(&then)
    }

    /// Saves the present boot for [`Hwd::ran_in_this_boot`]. After the check
    /// of the boot: a start killed before it must find the crash again. Where
    /// this fails the file names an earlier boot, and a killed daemon counts
    /// as a crash. Simulated hardware crashes with hwd, so nothing is saved.
    fn note_run_boot(&self) {
        let real = self.modules.iter().any(|module| module.real_hardware());
        let Some(boot) = self.boot_id.as_ref().filter(|_| real) else {
            return;
        };
        if let Err(e) = self.store.write_json(store::RUN_BOOT, boot) {
            eprintln!("hwd: cannot write {}: {e}", store::RUN_BOOT);
        }
    }

    /// The boot values are on the hardware, and with them the candidate that
    /// a killed daemon left there is off it.
    fn end_left_candidate(&mut self) {
        let Some(candidate_id) = self.left_candidate.take() else {
            return;
        };
        let reason = RevertReason::Shutdown;
        if let Err(e) = self
            .events
            .push_with_candidate(EventKind::CandidateReverted { reason }, candidate_id)
        {
            eprintln!("hwd: cannot record event: {e}");
        }
        if let Err(e) = self.store.remove(store::CANDIDATE) {
            eprintln!("hwd: cannot remove {}: {e}", store::CANDIDATE);
        }
    }

    /// Crash handling and boot-loop guard (step 5). Saves `guard.json`.
    ///
    /// Where only hwd died, in this boot, nothing is blamed or counted. A
    /// candidate it left is still on the hardware, so its marker stays until
    /// [`Hwd::reapply`] has written over it.
    ///
    /// While the factory values are unknown hwd writes nothing, so a crash
    /// cannot be blamed on its settings: no crash is counted and the guard
    /// is not tripped (a trip saved earlier stays on disk). The same holds
    /// while risk consent is missing: nothing is written then either, so no
    /// crash is counted and the count stays as it was.
    ///
    /// The candidate marker says which values the candidate itself changed
    /// (see [`CandidateMarker::own_changes`]), so what is blamed does not
    /// depend on when `lkg.json` was last saved. Of those, only the values
    /// that moved a knob away from its stable direction become failure
    /// points (see [`Hwd::moved_away_from_stable`]). `saved_factory` is every
    /// value of the factory file; `plain_base` is the saved LKG over every
    /// knob the saved files know, used for a marker without a base.
    fn check_boot(
        &mut self,
        unclean: bool,
        mut guard: GuardFile,
        saved_factory: &Values,
        plain_base: &Values,
    ) -> io::Result<()> {
        // A marker that cannot be checked is not taken as absent: that would
        // hide a crashed candidate and blame the crash on LKG.
        let had_candidate = self.store.try_exists(store::CANDIDATE)?;
        let only_hwd_died = unclean && self.ran_in_this_boot();
        if had_candidate {
            // A candidate was on the hardware. A damaged marker still means
            // that, with unknown values.
            let marker: Option<CandidateMarker> = self.load(store::CANDIDATE);
            if let Some(CandidateMarker::Based(ref f)) = marker
                && f.hardware_id
                    .as_deref()
                    .is_some_and(|hw| hw != self.hardware_id)
            {
                self.log(EventKind::StateForOtherHardware {
                    file: store::CANDIDATE.into(),
                });
            } else if only_hwd_died {
                self.left_candidate = Some(marker.and_then(CandidateMarker::into_id));
            } else if unclean {
                let candidate_id = marker.clone().and_then(CandidateMarker::into_id);
                let changes = marker
                    .map(|m| m.own_changes(saved_factory, plain_base))
                    .unwrap_or_default();
                // The event lists everything the candidate changed; only
                // values that moved away from stability become failure
                // points.
                let values: Values = changes
                    .iter()
                    .map(|(id, c)| (id.clone(), c.value))
                    .collect();
                let failed: Values = changes
                    .iter()
                    .filter(|&(id, c)| self.moved_away_from_stable(id, c))
                    .map(|(id, c)| (id.clone(), c.value))
                    .collect();
                self.add_failures(failed);
                self.save_failures()?;
                if let Err(e) = self
                    .events
                    .push_with_candidate(EventKind::CandidateCrashed { values }, candidate_id)
                {
                    eprintln!("hwd: cannot record event: {e}");
                }
            } else {
                self.log(EventKind::CandidateDiscardedOnShutdown);
            }
            if self.left_candidate.is_none() {
                self.store.remove(store::CANDIDATE)?;
            }
        }

        // Without valid consent hwd writes nothing, so the kept values were
        // not on the hardware in this or the earlier boots: an unclean boot
        // says nothing about them.
        let consent_missing = self.consent_required;
        if unclean && !only_hwd_died && !had_candidate && !consent_missing {
            let lkg_is_factory = self.lkg_is_factory();
            self.log(EventKind::UncleanBootAtLkg { lkg_is_factory });
        }

        if self.factory_unknown() {
            guard.quick_crash_count = 0;
            self.store.write_json(store::GUARD, &guard)?;
            self.guard_tripped = false;
            return Ok(());
        }

        if consent_missing {
            // Not counted, and nothing trips: the count and a trip saved
            // earlier stay as they are.
            self.store.write_json(store::GUARD, &guard)?;
            self.guard_tripped = guard.tripped;
            return Ok(());
        }

        if had_candidate || only_hwd_died {
            // The count is left as it was.
        } else if unclean {
            if !self.lkg_is_factory() && !self.store.exists(store::LKG_STABLE) {
                guard.quick_crash_count += 1;
            } else {
                guard.quick_crash_count = 0;
            }
        } else {
            guard.quick_crash_count = 0;
        }

        // Once tripped, the guard stays tripped until acknowledged.
        if guard.quick_crash_count >= 2 && !guard.tripped {
            guard.tripped = true;
            self.log(EventKind::BootLoopGuardTripped);
        }
        self.store.write_json(store::GUARD, &guard)?;
        self.guard_tripped = guard.tripped;
        Ok(())
    }

    /// Writes the boot/resume values to every knob and verifies them.
    ///
    /// - Monitor-only: clears `reapply_pending` and returns `Done`.
    /// - Guard tripped: factory. If all failures are `NotReady` and `!last_try`,
    ///   keeps LKG and stays writable with `reapply_pending = true`, returning
    ///   `RetryLater`; otherwise stops writing (monitor-only).
    /// - Otherwise LKG, judged by the modules first: a module's slowed cooling
    ///   values that it refuses go back to factory, in LKG too, and a module
    ///   that cannot check them is not written and counts as a failure (see
    ///   [`Hwd::restore_lkg`]). If all failures are `NotReady` and `!last_try`,
    ///   keeps LKG without falling back to factory or entering monitor-only,
    ///   sets `reapply_pending = true`, and returns `RetryLater`; otherwise
    ///   falls back to factory (or monitor-only if factory also fails).
    pub fn reapply(&mut self, now: Instant, last_try: bool) -> ReapplyOutcome {
        let outcome = self.write_boot_values(now, last_try);
        if outcome == ReapplyOutcome::Done && !self.monitor_only() {
            self.end_left_candidate();
        }
        outcome
    }

    fn write_boot_values(&mut self, now: Instant, last_try: bool) -> ReapplyOutcome {
        if self.monitor_only() {
            self.reapply_pending = false;
            self.reapply_gen = self.reapply_gen.wrapping_add(1);
            return ReapplyOutcome::Done;
        }
        if self.guard_tripped {
            let factory = self.factory.clone();
            let failures = self.restore(&factory, WriteIntent::Normal);
            self.clear_lkg_window();
            if failures.is_empty() {
                self.reapply_pending = false;
                self.reapply_gen = self.reapply_gen.wrapping_add(1);
                return ReapplyOutcome::Done;
            }
            if !last_try && all_not_ready(&failures) {
                self.reapply_pending = true;
                eprintln!(
                    "hwd: device not ready restoring factory values, will retry: {}",
                    describe(&failures)
                );
                return ReapplyOutcome::RetryLater;
            }
            self.reapply_pending = false;
            self.reapply_gen = self.reapply_gen.wrapping_add(1);
            let e =
                self.fail_tripped_factory_restore("restoring factory values at boot", &failures);
            eprintln!("hwd: {}", error_text(&e));
            return ReapplyOutcome::Done;
        }

        self.lower_overheated_cooling_in_lkg();
        let failures = self.restore_lkg();
        if failures.is_empty() {
            self.reapply_pending = false;
            self.reapply_gen = self.reapply_gen.wrapping_add(1);
            if !self.lkg_is_factory() {
                self.lkg_applied_at = Some(now);
            }
            return ReapplyOutcome::Done;
        }
        if !last_try && all_not_ready(&failures) {
            self.clear_lkg_window();
            self.reapply_pending = true;
            eprintln!(
                "hwd: device not ready applying last-known-good, will retry: {}",
                describe(&failures)
            );
            return ReapplyOutcome::RetryLater;
        }
        self.reapply_pending = false;
        self.reapply_gen = self.reapply_gen.wrapping_add(1);
        if let Err(e) = self.fall_back_to_factory(&failures) {
            eprintln!("hwd: applying last-known-good at boot: {e}");
        }
        ReapplyOutcome::Done
    }

    /// Whether every LKG value equals its factory value.
    pub(crate) fn lkg_is_factory(&self) -> bool {
        differing(&self.lkg, &self.factory).is_empty()
    }

    /// Stops writing to hardware for `reason`, keeping an earlier reason.
    fn enter_monitor_only(&mut self, reason: MonitorReason) {
        self.monitor.get_or_insert(reason);
    }
}

fn all_not_ready(failures: &[WriteFailure]) -> bool {
    !failures.is_empty()
        && failures
            .iter()
            .all(|f| matches!(f, WriteFailure::NotReady(_)))
}

struct LoadedBoot {
    file: BootFile,
    state_valid: bool,
    runtime_valid: bool,
}

fn read_boot_file(path: &Path) -> Option<BootFile> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_valid_boot_file(boot_id: Option<&str>, file: &BootFile, from_runtime: bool) -> bool {
    match boot_id {
        Some(id) => file.boot_id == id,
        None => from_runtime,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use aituner_hw_api::{HwError, HwModule};
    use aituner_hw_sim::{SimConfig, SimHandle, build};
    use aituner_platform::{BootScan, KernelLog, NoKernelLog, PlatformError};
    use aituner_schema::{
        ApiError, EventKind, Goal, KnobChange, KnobId, KnobSpec, KnobState, Rejection,
        RevertReason, Sample, ThermalLimit,
    };
    use aituner_schema::{KernelError, KernelErrorKind};
    use serde::de::DeserializeOwned;
    use tempfile::TempDir;

    use super::StartError;
    use crate::config::HwdConfig;
    use crate::core::{Hwd, MonitorReason, WriteFailure};
    use crate::store::{
        self, CandidateFile, FactoryFile, FailuresFile, GuardFile, KernelScanFile, ReadOutcome,
        Store,
    };

    const C3: &str = "cpu.co.core3";
    const C4: &str = "cpu.co.core4";
    const BOOST: &str = "cpu.boost_override_mhz";
    const POWER: &str = "gpu.power_limit_w";
    const SIM_ID: &str = "sim-cpu:8c+sim-gpu";

    fn k(s: &str) -> KnobId {
        s.parse().unwrap()
    }

    fn ch(knob: &str, value: i32) -> KnobChange {
        KnobChange {
            knob: k(knob),
            value,
        }
    }

    fn cfg(dir: &TempDir) -> HwdConfig {
        HwdConfig {
            socket_path: dir.path().join("hwd.sock"),
            state_dir: dir.path().join("state"),
            ..HwdConfig::default()
        }
    }

    fn state(dir: &TempDir) -> Store {
        Store::open(&dir.path().join("state")).unwrap()
    }

    /// Starts hwd on freshly built simulated hardware, which comes up with
    /// factory values like a rebooted machine.
    fn boot_with(dir: &TempDir, sim: SimConfig, now: Instant) -> (Hwd, SimHandle) {
        let (modules, handle) = build(&sim);
        let h = Hwd::start(&cfg(dir), modules, &NoKernelLog, now).expect("hwd starts");
        (h, handle)
    }

    fn boot(dir: &TempDir) -> (Hwd, SimHandle) {
        boot_with(dir, SimConfig::default(), Instant::now())
    }

    /// First start, goal set, and core 3 promoted to `-5` as LKG.
    fn with_lkg(dir: &TempDir) -> (Hwd, SimHandle) {
        let (mut h, sim) = boot(dir);
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        (h, sim)
    }

    fn file<T: DeserializeOwned + std::fmt::Debug>(dir: &TempDir, name: &str) -> T {
        match state(dir).read_json(name) {
            ReadOutcome::Ok(v) => v,
            other => panic!("{name} not readable: {other:?}"),
        }
    }

    fn exists(dir: &TempDir, name: &str) -> bool {
        state(dir).exists(name)
    }

    fn kinds(h: &Hwd) -> Vec<EventKind> {
        h.events_since(0).into_iter().map(|e| e.kind).collect()
    }

    fn new_kinds(h: &Hwd, seq: u64) -> Vec<EventKind> {
        h.events_since(seq).into_iter().map(|e| e.kind).collect()
    }

    fn knob(h: &Hwd, id: &str) -> KnobState {
        h.knobs()
            .into_iter()
            .find(|s| s.spec.id.as_str() == id)
            .unwrap_or_else(|| panic!("no knob {id}"))
    }

    fn corrupt(name: &str) -> EventKind {
        EventKind::StateCorrupt { file: name.into() }
    }

    /// Factory values of the default simulator, read from a fresh build.
    fn sim_factory() -> BTreeMap<KnobId, i32> {
        let (mut modules, _) = build(&SimConfig::default());
        let mut values = BTreeMap::new();
        for m in &mut modules {
            for spec in m.knobs() {
                let v = m.read_knob(&spec.id).unwrap();
                values.insert(spec.id, v);
            }
        }
        values
    }

    /// What is told of the starts that followed no orderly shutdown.
    fn unclean_id(h: &Hwd) -> String {
        h.status().unclean_start_id.expect("it is told")
    }

    #[test]
    fn an_unclean_start_is_told_where_the_log_does_not_tell_of_it() {
        let unreadable = |dir: &TempDir| {
            fs::write(state(dir).path(store::FACTORY), b"{").unwrap();
        };
        let gone = |dir: &TempDir| {
            fs::remove_file(state(dir).path(store::FACTORY)).unwrap();
        };
        let other_marker = |dir: &TempDir| {
            let marker = CandidateFile {
                hardware_id: Some("other".into()),
                candidate_id: None,
                base: BTreeMap::new(),
                values: BTreeMap::new(),
                dirs: BTreeMap::new(),
            };
            state(dir).write_json(store::CANDIDATE, &marker).unwrap();
        };
        let nothing = |_: &TempDir| {};
        type Damage = fn(&TempDir);
        let cases: [(&str, Damage); 4] = [
            ("the log tells of it", nothing),
            ("factory unreadable", unreadable),
            ("factory gone", gone),
            ("candidate of other hardware", other_marker),
        ];
        for (case, damage) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (h, _) = boot(&dir);
            let first = unclean_id(&h);
            drop(h);
            damage(&dir);
            let (mut h, _) = boot(&dir);
            let second = unclean_id(&h);
            assert_ne!(first, second, "{case}");
            // An orderly shutdown leaves it as it was.
            h.shutdown();
            drop(h);
            let (h, _) = boot(&dir);
            assert_eq!(unclean_id(&h), second, "{case}");
        }
    }

    #[test]
    fn first_start_captures_factory() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = boot(&dir);
        let factory: FactoryFile = file(&dir, store::FACTORY);
        assert_eq!(factory.hardware_id, SIM_ID);
        assert_eq!(factory.values, sim_factory());
        assert_eq!(factory.values.len(), 11);
        assert_eq!(factory.values[&k(POWER)], 285);
        let st = h.status();
        assert_eq!(st.hardware_id, SIM_ID);
        assert!(!st.monitor_only && !st.guard_tripped && !st.candidate_active);
        assert_eq!(file::<GuardFile>(&dir, store::GUARD), GuardFile::default());
        assert!(kinds(&h).is_empty(), "{:?}", kinds(&h));
        assert_eq!(h.lkg_applied_at(), None);
        let s = knob(&h, C3);
        assert_eq!((s.factory, s.lkg, s.current), (0, 0, 0));
    }

    #[test]
    fn start_keeps_saved_factory_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut values = sim_factory();
        values.insert(k(C3), -3);
        let saved = FactoryFile {
            hardware_id: SIM_ID.into(),
            values,
        };
        state(&dir).write_json(store::FACTORY, &saved).unwrap();

        // The hardware reads 0, but the saved factory value wins and, with
        // no LKG on disk, is what goes on the hardware.
        let (h, sim) = boot(&dir);
        assert_eq!(knob(&h, C3).factory, -3);
        assert_eq!(knob(&h, C3).lkg, -3);
        assert_eq!(sim.value(&k(C3)), -3);
        assert_eq!(file::<FactoryFile>(&dir, store::FACTORY), saved);
        assert!(!h.status().monitor_only);
    }

    #[test]
    fn restart_applies_lkg() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        assert!(exists(&dir, store::CLEAN));
        drop(h);

        let now = Instant::now() + Duration::from_secs(3);
        let (h, sim) = boot_with(&dir, SimConfig::default(), now);
        assert_eq!(sim.value(&k(C3)), -5);
        let s = knob(&h, C3);
        assert_eq!((s.factory, s.lkg, s.current), (0, -5, -5));
        assert_eq!(h.status().goal, Some(Goal::CoolPerformance));
        assert_eq!(h.lkg_applied_at(), Some(now));
        assert_eq!(h.last_heartbeat(), now);
        assert!(!exists(&dir, store::CLEAN));
        assert_eq!(file::<GuardFile>(&dir, store::GUARD), GuardFile::default());
    }

    #[test]
    fn unclean_start_with_candidate_marks_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        drop(h);

        let (h, sim) = boot(&dir);
        let crashed = kinds(&h)
            .into_iter()
            .find(|e| matches!(e, EventKind::CandidateCrashed { .. }))
            .expect("CandidateCrashed recorded");
        assert!(crashed.is_mandatory_consult());
        let EventKind::CandidateCrashed { values } = crashed else {
            unreachable!()
        };
        assert_eq!(values.get(&k(C3)), Some(&-10));
        let failures = failures_of(&dir);
        assert!(failures[&k(C3)].contains(&-10), "{failures:?}");
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(!exists(&dir, store::CANDIDATE));
        assert!(!h.status().candidate_active);
        // A crash with a candidate on the hardware does not count against LKG.
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 0);
    }

    #[test]
    fn failures_are_loaded_before_promote() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        drop(h);
        let (mut h, _sim) = boot(&dir);
        h.shutdown();
        drop(h);

        // Only the file can tell this start about the failure at -10.
        let (mut h, _sim) = boot(&dir);
        let now = Instant::now();
        assert_eq!(
            h.apply_candidate(&[ch(C3, -8)], now),
            Err(ApiError::KnobRejected {
                knob: k(C3),
                rejection: Rejection::MarginTooSmall {
                    failed_at: -10,
                    min_margin_steps: 3,
                },
            })
        );
        assert!(!h.status().candidate_active);
    }

    #[test]
    fn failures_of_other_hardware_are_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);

        let other = crate::store::FailuresFile {
            hardware_id: "other-cpu+other-gpu".into(),
            values: BTreeMap::from([(k(C3), vec![-10])]),
        };
        state(&dir).write_json(store::FAILURES, &other).unwrap();

        let (mut h, _sim) = boot(&dir);
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert!(kinds(&h).contains(&EventKind::StateForOtherHardware {
            file: store::FAILURES.into(),
        }));
        assert_eq!(h.apply_candidate(&[ch(C3, -10)], Instant::now()), Ok(()));
    }

    #[test]
    fn legacy_failures_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);

        let legacy = BTreeMap::from([(k(C3), vec![-10])]);
        state(&dir).write_json(store::FAILURES, &legacy).unwrap();

        let (mut h, _sim) = boot(&dir);
        assert_eq!(h.failures, BTreeMap::from([(k(C3), vec![-10])]));
        assert!(!kinds(&h).iter().any(|e| matches!(
            e,
            EventKind::StateForOtherHardware { .. } | EventKind::StateCorrupt { .. }
        )));
        let err = h
            .apply_candidate(&[ch(C3, -8)], Instant::now())
            .unwrap_err();
        assert_eq!(
            err,
            ApiError::KnobRejected {
                knob: k(C3),
                rejection: Rejection::MarginTooSmall {
                    failed_at: -10,
                    min_margin_steps: 3,
                },
            }
        );

        // Next failure write persists in the new FailuresFile format.
        h.apply_candidate(&[ch(C4, -5)], Instant::now()).unwrap();
        h.mark_candidate_failed(String::new()).unwrap();
        let saved: crate::store::FailuresFile = file(&dir, store::FAILURES);
        assert_eq!(saved.hardware_id, SIM_ID);
        assert_eq!(
            saved.values,
            BTreeMap::from([(k(C3), vec![-10]), (k(C4), vec![-5])])
        );
    }

    #[test]
    fn failures_file_records_hardware_id() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        h.mark_candidate_failed(String::new()).unwrap();
        let saved: crate::store::FailuresFile = file(&dir, store::FAILURES);
        assert_eq!(saved.hardware_id, SIM_ID);
        assert_eq!(saved.values, BTreeMap::from([(k(C3), vec![-10])]));

        // Crash path also writes FailuresFile with hardware_id.
        h.apply_candidate(&[ch(C4, -5)], Instant::now()).unwrap();
        drop(h);
        let (_h, _sim) = boot(&dir);
        let saved: crate::store::FailuresFile = file(&dir, store::FAILURES);
        assert_eq!(saved.hardware_id, SIM_ID);
        assert_eq!(
            saved.values,
            BTreeMap::from([(k(C3), vec![-10]), (k(C4), vec![-5])])
        );
    }

    #[test]
    fn candidate_marker_of_other_hardware_blames_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);

        let mut base = sim_factory();
        base.insert(k(C3), -5);
        let mut values = base.clone();
        values.insert(k(C4), -10);
        let marker = CandidateFile {
            hardware_id: Some("other-cpu+other-gpu".into()),
            candidate_id: None,
            base,
            values,
            dirs: BTreeMap::new(),
        };
        state(&dir).write_json(store::CANDIDATE, &marker).unwrap();

        let (h, sim) = boot(&dir);
        assert!(!exists(&dir, store::CANDIDATE));
        assert!(!exists(&dir, store::FAILURES));
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        let all = kinds(&h);
        assert!(
            all.contains(&EventKind::StateForOtherHardware {
                file: store::CANDIDATE.into(),
            }),
            "{all:?}"
        );
        assert!(
            !all.iter().any(|e| matches!(
                e,
                EventKind::CandidateCrashed { .. }
                    | EventKind::CandidateDiscardedOnShutdown
                    | EventKind::UncleanBootAtLkg { .. }
            )),
            "{all:?}"
        );
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 0);
        assert_eq!(sim.value(&k(C3)), -5);
    }

    #[test]
    fn clean_shutdown_reverts_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        h.shutdown();
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(exists(&dir, store::CLEAN));
        assert!(!exists(&dir, store::CANDIDATE));
        assert_eq!(
            kinds(&h).last(),
            Some(&EventKind::CandidateReverted {
                reason: RevertReason::Shutdown
            })
        );
        drop(h);

        let seq = {
            let log = crate::store::EventLog::open(&state(&dir)).unwrap();
            log.last_seq()
        };
        let (h, sim) = boot(&dir);
        let new = new_kinds(&h, seq);
        assert!(
            !new.iter().any(|e| matches!(
                e,
                EventKind::CandidateCrashed { .. } | EventKind::CandidateDiscardedOnShutdown
            )),
            "{new:?}"
        );
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(!exists(&dir, store::FAILURES));
    }

    #[test]
    fn shutdown_without_candidate_only_marks_clean() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        let seq = h.status().last_event_seq;
        h.shutdown();
        assert!(exists(&dir, store::CLEAN));
        assert!(new_kinds(&h, seq).is_empty());
        assert_eq!(sim.value(&k(C3)), -5);
    }

    /// It is no shutdown that somebody asked for: whoever counts the starts
    /// that followed none is told. The candidate is off all the same, so
    /// that the computer going down later says nothing about any value.
    #[test]
    fn a_shutdown_after_a_failure_is_told_as_none_and_blames_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        let known = unclean_id(&h);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        h.shutdown_after_failure();
        assert_eq!(sim.value(&k(C3)), -5);
        let seq = h.status().last_event_seq;
        drop(h);
        let (mut h, _) = boot(&dir);
        let told = unclean_id(&h);
        assert_ne!(told, known);
        let blamed = |e: &EventKind| {
            matches!(
                e,
                EventKind::UncleanBootAtLkg { .. } | EventKind::CandidateCrashed { .. }
            )
        };
        assert!(!new_kinds(&h, seq).iter().any(blamed));
        assert!(!exists(&dir, store::FAILURES));
        // An orderly one after it tells of nothing new.
        h.shutdown();
        drop(h);
        assert_eq!(unclean_id(&boot(&dir).0), told);
    }

    #[test]
    fn shutdown_marks_clean_even_if_revert_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        sim.set_fail_writes(true);
        h.shutdown();
        assert!(exists(&dir, store::CLEAN));
        assert!(!h.status().candidate_active);
        assert!(
            kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. }))
        );
    }

    #[test]
    fn candidate_left_after_clean_shutdown_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        h.shutdown();
        drop(h);
        let mut candidate = sim_factory();
        candidate.insert(k(C3), -5);
        state(&dir)
            .write_json(store::CANDIDATE, &candidate)
            .unwrap();

        let (h, sim) = boot(&dir);
        assert!(kinds(&h).contains(&EventKind::CandidateDiscardedOnShutdown));
        assert!(
            !kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::CandidateCrashed { .. }))
        );
        assert!(!exists(&dir, store::CANDIDATE));
        assert!(!exists(&dir, store::FAILURES));
        assert_eq!(sim.value(&k(C3)), 0);
    }

    #[test]
    fn corrupt_candidate_after_crash_is_still_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);
        fs::write(state(&dir).path(store::CANDIDATE), "{").unwrap();

        let (h, sim) = boot(&dir);
        let all = kinds(&h);
        assert!(all.contains(&corrupt(store::CANDIDATE)), "{all:?}");
        assert!(
            all.contains(&EventKind::CandidateCrashed {
                values: BTreeMap::new()
            }),
            "{all:?}"
        );
        assert!(!exists(&dir, store::CANDIDATE));
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 0);
    }

    /// Crashes with the saved LKG at core 3 `-5` and leaves `marker` as the
    /// candidate marker, then starts again.
    fn boot_after_crash_with_marker(marker: &impl serde::Serialize) -> (TempDir, Hwd) {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);
        state(&dir).write_json(store::CANDIDATE, marker).unwrap();
        let (h, _sim) = boot(&dir);
        (dir, h)
    }

    fn failures_of(dir: &TempDir) -> BTreeMap<KnobId, Vec<i32>> {
        file::<FailuresFile>(dir, store::FAILURES).values
    }

    #[test]
    fn marker_in_the_earlier_format_is_compared_with_saved_lkg() {
        // Only the full set of values: core 3 equals the saved LKG, core 4
        // does not.
        let mut candidate = sim_factory();
        candidate.insert(k(C3), -5);
        candidate.insert(k(C4), -7);
        let (dir, h) = boot_after_crash_with_marker(&candidate);
        assert_eq!(failures_of(&dir), BTreeMap::from([(k(C4), vec![-7])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C4), -7)])
            }]
        );
        assert!(!exists(&dir, store::CANDIDATE));
    }

    #[test]
    fn marker_base_decides_what_is_blamed_not_saved_lkg() {
        // The marker was built on LKG with core 3 at `-5`, but lkg.json was
        // saved as factory afterwards. Core 3 is still inherited, not blamed.
        let mut base = sim_factory();
        base.insert(k(C3), -5);
        let mut values = base.clone();
        values.insert(k(C4), -7);
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);
        state(&dir).write_json(store::LKG, &sim_factory()).unwrap();
        state(&dir)
            .write_json(
                store::CANDIDATE,
                &CandidateFile {
                    hardware_id: Some(SIM_ID.into()),
                    candidate_id: None,
                    base,
                    values,
                    dirs: BTreeMap::new(),
                },
            )
            .unwrap();

        let (h, _sim) = boot(&dir);
        assert_eq!(failures_of(&dir), BTreeMap::from([(k(C4), vec![-7])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C4), -7)])
            }]
        );
    }

    #[test]
    fn knob_missing_from_marker_base_is_blamed_only_off_factory() {
        // Cores 5 and 6 are not in the base: core 5 holds its factory value,
        // core 6 does not.
        let values = sim_factory();
        let mut base = values.clone();
        base.remove(&k("cpu.co.core5"));
        base.remove(&k("cpu.co.core6"));
        let mut values = values;
        values.insert(k("cpu.co.core6"), -3);
        // Core 7 moved up from its factory value, toward stability.
        values.insert(k("cpu.co.core7"), 2);
        let (dir, h) = boot_after_crash_with_marker(&CandidateFile {
            hardware_id: None,
            candidate_id: None,
            base,
            values,
            dirs: BTreeMap::new(),
        });
        assert_eq!(
            failures_of(&dir),
            BTreeMap::from([(k("cpu.co.core6"), vec![-3])])
        );
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k("cpu.co.core6"), -3), (k("cpu.co.core7"), 2)])
            }]
        );
    }

    #[test]
    fn plain_marker_blames_only_moves_away_from_stable() {
        // Earlier format: core 3 goes up from the saved LKG (-5 to 0),
        // core 4 down.
        let mut candidate = sim_factory();
        candidate.insert(k(C3), 0);
        candidate.insert(k(C4), -5);
        let (dir, h) = boot_after_crash_with_marker(&candidate);
        assert_eq!(failures_of(&dir), BTreeMap::from([(k(C4), vec![-5])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C3), 0), (k(C4), -5)])
            }]
        );
    }

    #[test]
    fn candidate_moving_a_knob_toward_stable_is_not_a_failure_point() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        // Core 3 goes back up from LKG's -5 to factory, core 4 down to -5.
        h.apply_candidate(&[ch(C3, 0), ch(C4, -5)], Instant::now())
            .unwrap();
        drop(h);

        let (h, _sim) = boot(&dir);
        assert_eq!(failures_of(&dir), BTreeMap::from([(k(C4), vec![-5])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C3), 0), (k(C4), -5)])
            }]
        );
    }

    /// Wraps a module while preserving a fixed `hardware_id`, simulating the
    /// same machine with fewer knobs exposed.
    struct WithHardwareId {
        inner: Box<dyn HwModule>,
        hardware_id: &'static str,
    }

    impl HwModule for WithHardwareId {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn hardware_id(&self) -> String {
            self.hardware_id.into()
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
            self.inner.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.inner.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.inner.thermal_limits()
        }
    }

    /// Boots the simulator on the same hardware id while exposing only `cores`
    /// CPU cores, so the higher cores are hidden.
    fn boot_with_cores(dir: &TempDir, cores: u8) -> (Hwd, SimHandle) {
        let sim = SimConfig {
            cpu_cores: cores,
            ..SimConfig::default()
        };
        let (mut modules, handle) = build(&sim);
        let cpu = modules.remove(0);
        modules.insert(
            0,
            Box::new(WithHardwareId {
                inner: cpu,
                hardware_id: "sim-cpu:8c",
            }),
        );
        let h = Hwd::start(&cfg(dir), modules, &NoKernelLog, Instant::now()).expect("hwd starts");
        (h, handle)
    }

    #[test]
    fn hidden_knob_moved_toward_stable_is_not_a_failure_point() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        // Core 3 goes back up from -5 to 0, core 4 down to -5.
        h.apply_candidate(&[ch(C3, 0), ch(C4, -5)], Instant::now())
            .unwrap();
        drop(h);

        // Neither core is exposed at the next boot.
        let (h, _sim) = boot_with_cores(&dir, 3);
        assert_eq!(failures_of(&dir), BTreeMap::from([(k(C4), vec![-5])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C3), 0), (k(C4), -5)])
            }]
        );
        drop(h);

        // Later, with all cores back, core 3 can still be promoted past 0.
        let (mut h, _sim) = boot(&dir);
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -6)], now).unwrap();
        h.promote_candidate(now).unwrap();
        assert_eq!(knob(&h, C3).lkg, -6);
    }

    #[test]
    fn hidden_power_limit_lowered_from_promoted_is_not_a_failure_point() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(POWER, 260)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(POWER, 250)], now).unwrap();
        drop(h);

        let (modules, _sim) = gpu_read_only();
        let h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();
        assert!(failures_of(&dir).is_empty(), "{:?}", failures_of(&dir));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(POWER), 250)])
            }]
        );
    }

    #[test]
    fn hidden_knob_moved_away_from_stable_is_blamed_through_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        drop(h);

        let (h, _sim) = boot_with_cores(&dir, 3);
        assert_eq!(failures_of(&dir), BTreeMap::from([(k(C3), vec![-10])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C3), -10)])
            }]
        );
    }

    #[test]
    fn hidden_knob_in_a_marker_without_directions_is_listed_not_blamed() {
        // The earlier `{base, values}` format: no direction is known for a
        // knob that is not exposed, so nothing is blamed for it.
        let mut base = sim_factory();
        base.insert(k(C3), -5);
        let mut values = base.clone();
        values.insert(k(C3), -10);
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);
        state(&dir)
            .write_json(
                store::CANDIDATE,
                &serde_json::json!({ "base": base, "values": values }),
            )
            .unwrap();

        let (h, _sim) = boot_with_cores(&dir, 3);
        assert!(failures_of(&dir).is_empty(), "{:?}", failures_of(&dir));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C3), -10)])
            }]
        );
    }

    /// First start with the power limit promoted to 260 (factory is 285),
    /// then `candidate` applied and a crash.
    fn crash_with_power_candidate(power: i32) -> (TempDir, Hwd) {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(POWER, 260)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(POWER, power)], now).unwrap();
        drop(h);
        let (h, _sim) = boot_with(&dir, SimConfig::default(), Instant::now());
        (dir, h)
    }

    #[test]
    fn raising_a_power_limit_is_a_failure_point() {
        let (dir, h) = crash_with_power_candidate(270);
        assert_eq!(failures_of(&dir), BTreeMap::from([(k(POWER), vec![270])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(POWER), 270)])
            }]
        );
    }

    #[test]
    fn lowering_a_power_limit_is_not_a_failure_point() {
        let (dir, h) = crash_with_power_candidate(250);
        assert!(!exists(&dir, store::FAILURES) || failures_of(&dir).is_empty());
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(POWER), 250)])
            }]
        );
    }

    #[test]
    fn boot_loop_guard_trips_after_two_quick_crashes() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);

        let (h, sim) = boot(&dir);
        assert!(!h.status().guard_tripped);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 1);
        drop(h);

        let (mut h, sim) = boot(&dir);
        assert!(h.status().guard_tripped);
        assert_eq!(sim.value(&k(C3)), 0);
        assert!(kinds(&h).contains(&EventKind::BootLoopGuardTripped));
        assert_eq!(
            file::<GuardFile>(&dir, store::GUARD),
            GuardFile {
                quick_crash_count: 2,
                tripped: true
            }
        );
        assert_eq!(h.lkg_applied_at(), None);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::GuardTripped)
        );
        // LKG is kept until the user acknowledges.
        assert_eq!(knob(&h, C3).lkg, -5);
        assert_eq!(knob(&h, C3).current, 0);
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], -5);

        assert_eq!(h.acknowledge_guard(), Ok(()));
        assert!(!h.status().guard_tripped);
        assert_eq!(knob(&h, C3).lkg, 0);
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], 0);
        assert_eq!(file::<GuardFile>(&dir, store::GUARD), GuardFile::default());
        assert_eq!(kinds(&h).last(), Some(&EventKind::GuardAcknowledged));
        assert_eq!(h.acknowledge_guard(), Err(ApiError::GuardNotTripped));
        assert_eq!(h.apply_candidate(&[ch(C3, -5)], Instant::now()), Ok(()));
    }

    #[test]
    fn sleep_reverts_candidate_and_resume_reapplies_lkg() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C4, -5)], Instant::now()).unwrap();
        assert_eq!(sim.value(&k(C4)), -5);

        h.prepare_for_sleep();
        assert!(h.sleeping);
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C4)), 0);
        assert_eq!(
            kinds(&h).last(),
            Some(&EventKind::CandidateReverted {
                reason: RevertReason::Sleep
            })
        );

        // The hardware forgot its settings while asleep.
        sim.reset_to_factory();
        assert_eq!(sim.value(&k(C3)), 0);
        h.resume_after_sleep(Instant::now());
        assert!(!h.sleeping);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(sim.value(&k(C4)), 0);
    }

    #[test]
    fn apply_while_sleeping_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        h.prepare_for_sleep();
        assert_eq!(
            h.apply_candidate(&[ch(C4, -5)], Instant::now()),
            Err(ApiError::Sleeping)
        );
        assert_eq!(sim.value(&k(C4)), 0);

        h.resume_after_sleep(Instant::now());
        assert_eq!(h.apply_candidate(&[ch(C4, -5)], Instant::now()), Ok(()));
        assert_eq!(sim.value(&k(C4)), -5);
    }

    #[test]
    fn resume_drops_leftover_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C4, -5)], Instant::now()).unwrap();
        // No going-to-sleep event was seen, so `sleeping` was never set.
        assert!(!h.sleeping);
        h.resume_after_sleep(Instant::now());
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C4)), 0);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(
            kinds(&h).last(),
            Some(&EventKind::CandidateReverted {
                reason: RevertReason::Sleep
            })
        );
        assert!(!exists(&dir, store::CANDIDATE));
    }

    #[test]
    fn resume_restarts_lkg_window() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        state(&dir).touch(store::LKG_STABLE).unwrap();
        assert!(exists(&dir, store::LKG_STABLE));
        let t = Instant::now() + Duration::from_secs(60);
        h.prepare_for_sleep();
        h.resume_after_sleep(t);
        assert!(!exists(&dir, store::LKG_STABLE));
        assert_eq!(h.lkg_applied_at(), Some(t));
    }

    #[test]
    fn resume_with_tripped_guard_writes_factory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        h.guard_tripped = true;
        h.prepare_for_sleep();
        h.resume_after_sleep(Instant::now());
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(h.lkg_applied_at(), None);
        // LKG is kept until the guard is acknowledged.
        assert_eq!(knob(&h, C3).lkg, -5);
        assert!(!h.sleeping);
    }

    #[test]
    fn resume_in_monitor_only_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, sim) = with_lkg(&dir);
        state(&dir).touch(store::LKG_STABLE).unwrap();
        h.monitor = Some(MonitorReason::RevertFailed);
        h.prepare_for_sleep();
        assert!(h.sleeping);
        sim.reset_to_factory();
        h.resume_after_sleep(Instant::now());
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(h.lkg_applied_at(), None);
        assert!(!exists(&dir, store::LKG_STABLE));
        assert!(!h.sleeping);
    }

    #[test]
    fn tripped_guard_survives_clean_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);
        let (h, _sim) = boot(&dir);
        drop(h);
        let (h, _sim) = boot(&dir);
        assert!(h.status().guard_tripped);
        drop(h);
        // Another crash while tripped keeps counting but trips nothing new.
        let (mut h, _sim) = boot(&dir);
        assert!(h.status().guard_tripped);
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 3);
        h.shutdown();
        drop(h);

        let (h, sim) = boot(&dir);
        assert!(h.status().guard_tripped);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(knob(&h, C3).lkg, -5);
        assert_eq!(
            file::<GuardFile>(&dir, store::GUARD),
            GuardFile {
                quick_crash_count: 0,
                tripped: true
            }
        );
        // The trip is reported once, not on every start that finds it.
        let trips = kinds(&h)
            .iter()
            .filter(|e| **e == EventKind::BootLoopGuardTripped)
            .count();
        assert_eq!(trips, 1);
    }

    #[test]
    fn stable_marker_resets_count() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        for _ in 0..3 {
            // start deletes the marker on every boot, so it is put back
            // before each round.
            state(&dir).touch(store::LKG_STABLE).unwrap();
            drop(h);
            let (next, sim) = boot(&dir);
            assert!(!next.status().guard_tripped);
            assert_eq!(sim.value(&k(C3)), -5);
            assert!(!exists(&dir, store::LKG_STABLE));
            h = next;
        }
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 0);
    }

    fn unclean_events(h: &Hwd) -> Vec<EventKind> {
        h.events_since(0)
            .into_iter()
            .map(|e| e.kind)
            .filter(|k| matches!(k, EventKind::UncleanBootAtLkg { .. }))
            .collect()
    }

    #[test]
    fn unclean_boot_without_candidate_logs_event() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        assert!(unclean_events(&h).is_empty());
        drop(h);
        let (h, _sim) = boot(&dir);
        assert_eq!(
            unclean_events(&h),
            vec![EventKind::UncleanBootAtLkg {
                lkg_is_factory: false
            }]
        );
        assert!(
            EventKind::UncleanBootAtLkg {
                lkg_is_factory: false
            }
            .is_mandatory_consult()
        );
        // A clean shutdown leaves no such event behind.
        let mut h = h;
        h.shutdown();
        drop(h);
        let (h, _sim) = boot(&dir);
        assert_eq!(unclean_events(&h).len(), 1);
    }

    #[test]
    fn unclean_boot_on_factory_values_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = boot(&dir);
        drop(h);
        let (h, _sim) = boot(&dir);
        assert_eq!(
            unclean_events(&h),
            vec![EventKind::UncleanBootAtLkg {
                lkg_is_factory: true
            }]
        );
    }

    #[test]
    fn crash_with_factory_lkg_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        for _ in 0..3 {
            drop(h);
            let (next, _sim) = boot(&dir);
            assert!(!next.status().guard_tripped);
            assert_eq!(next.lkg_applied_at(), None);
            h = next;
        }
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 0);
    }

    #[test]
    fn hardware_change_goes_monitor_only() {
        let dir = tempfile::tempdir().unwrap();
        let saved = FactoryFile {
            hardware_id: "other-cpu+other-gpu".into(),
            values: BTreeMap::from([(k(C3), -7)]),
        };
        state(&dir).write_json(store::FACTORY, &saved).unwrap();

        let (mut h, sim) = boot(&dir);
        assert!(h.status().monitor_only);
        assert!(kinds(&h).contains(&EventKind::HardwareChanged {
            expected: "other-cpu+other-gpu".into(),
            found: SIM_ID.into(),
        }));
        assert_eq!(sim.value(&k(C3)), 0);
        // The saved factory map belongs to other hardware: never written,
        // and the reset says so instead of reporting it done.
        assert_eq!(h.factory_reset(), Err(ApiError::MonitorOnly));
        assert!(!h.status().stopped);
        assert_eq!(sim.value(&k(C3)), 0);
        assert!(!exists(&dir, store::LKG));
        assert_eq!(file::<FactoryFile>(&dir, store::FACTORY), saved);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::MonitorOnly)
        );
    }

    #[test]
    fn corrupt_lkg_falls_back_to_factory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);
        fs::write(state(&dir).path(store::LKG), "{").unwrap();

        let (h, sim) = boot(&dir);
        assert!(kinds(&h).contains(&corrupt(store::LKG)));
        assert_eq!(knob(&h, C3).lkg, 0);
        assert_eq!(sim.value(&k(C3)), 0);
        assert!(!h.status().monitor_only);
        assert_eq!(h.lkg_applied_at(), None);
    }

    #[test]
    fn corrupt_factory_goes_monitor_only() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);
        fs::write(state(&dir).path(store::FACTORY), "{").unwrap();

        let (mut h, sim) = boot(&dir);
        assert!(h.status().monitor_only);
        assert!(kinds(&h).contains(&corrupt(store::FACTORY)));
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(h.factory_reset(), Err(ApiError::MonitorOnly));
        assert_eq!(sim.value(&k(C3)), 0);
        // The damaged file is left for inspection, not replaced.
        assert_eq!(fs::read(state(&dir).path(store::FACTORY)).unwrap(), b"{");
    }

    #[test]
    fn corrupt_goal_guard_and_failures_take_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);
        for name in [store::GOAL, store::GUARD, store::FAILURES] {
            fs::write(state(&dir).path(name), "{").unwrap();
        }

        let (h, sim) = boot(&dir);
        let all = kinds(&h);
        for name in [store::GOAL, store::GUARD, store::FAILURES] {
            assert!(all.contains(&corrupt(name)), "{name}: {all:?}");
        }
        assert_eq!(h.status().goal, None);
        assert!(!h.status().guard_tripped);
        assert_eq!(file::<GuardFile>(&dir, store::GUARD), GuardFile::default());
        assert_eq!(sim.value(&k(C3)), -5);
    }

    #[test]
    fn boot_lkg_mismatch_falls_back_to_factory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);

        // Writes to core 3 are silently ignored on this boot.
        let sim_cfg = SimConfig {
            ignore_writes: vec![k(C3)],
            ..SimConfig::default()
        };
        let (h, sim) = boot_with(&dir, sim_cfg, Instant::now());
        let all = kinds(&h);
        assert!(
            all.contains(&EventKind::ReadbackMismatch {
                knob: k(C3),
                wrote: -5,
                read: 0
            }),
            "{all:?}"
        );
        assert!(
            all.iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. })),
            "{all:?}"
        );
        assert!(!h.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), 0);
        let s = knob(&h, C3);
        assert_eq!((s.lkg, s.current), (0, 0));
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], 0);
        assert_eq!(h.lkg_applied_at(), None);
    }

    #[test]
    fn boot_write_failure_goes_monitor_only_but_reset_still_writes() {
        let dir = tempfile::tempdir().unwrap();
        // A saved factory value that differs from what the fresh simulator
        // holds, so a later write is visible.
        let mut values = sim_factory();
        values.insert(k(C3), -3);
        let saved = FactoryFile {
            hardware_id: SIM_ID.into(),
            values,
        };
        state(&dir).write_json(store::FACTORY, &saved).unwrap();

        let (modules, sim) = build(&SimConfig::default());
        sim.set_fail_writes(true);
        let mut h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();
        assert!(h.status().monitor_only);
        assert!(
            kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. }))
        );
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(h.lkg_applied_at(), None);

        // This monitor-only mode came from a failed revert, so a factory
        // reset still tries the hardware.
        sim.set_fail_writes(false);
        assert_eq!(h.factory_reset(), Ok(()));
        assert_eq!(sim.value(&k(C3)), -3);
        assert!(h.status().monitor_only);
    }

    /// Boots with a promoted LKG, shuts down cleanly and returns the bytes
    /// of `lkg.json`.
    fn lkg_then_clean_shutdown(dir: &TempDir) -> Vec<u8> {
        let (mut h, _sim) = with_lkg(dir);
        h.shutdown();
        drop(h);
        fs::read(state(dir).path(store::LKG)).unwrap()
    }

    /// Two restarts without shutdown in a state where hwd writes nothing:
    /// no crash is counted, the guard never trips and LKG stays as it was.
    fn assert_no_guard_while_not_writing(dir: &TempDir, lkg_before: &[u8]) {
        let (h, _sim) = boot(dir);
        assert!(h.status().monitor_only);
        drop(h);
        let (h, _sim) = boot(dir);
        drop(h);
        let (mut h, sim) = boot(dir);
        assert!(h.status().monitor_only);
        assert!(!h.status().guard_tripped);
        assert!(!kinds(&h).contains(&EventKind::BootLoopGuardTripped));
        assert_eq!(file::<GuardFile>(dir, store::GUARD).quick_crash_count, 0);
        assert_eq!(h.acknowledge_guard(), Err(ApiError::GuardNotTripped));
        assert_eq!(fs::read(state(dir).path(store::LKG)).unwrap(), lkg_before);
        assert_eq!(sim.value(&k(C3)), 0);
    }

    #[test]
    fn hardware_change_does_not_count_crashes() {
        let dir = tempfile::tempdir().unwrap();
        let lkg_before = lkg_then_clean_shutdown(&dir);
        let mut saved: FactoryFile = file(&dir, store::FACTORY);
        saved.hardware_id = "other-cpu+other-gpu".into();
        state(&dir).write_json(store::FACTORY, &saved).unwrap();
        assert_no_guard_while_not_writing(&dir, &lkg_before);
    }

    #[test]
    fn corrupt_factory_does_not_count_crashes() {
        let dir = tempfile::tempdir().unwrap();
        let lkg_before = lkg_then_clean_shutdown(&dir);
        fs::write(state(&dir).path(store::FACTORY), "{").unwrap();
        assert_no_guard_while_not_writing(&dir, &lkg_before);
    }

    #[test]
    fn start_without_writable_knob_saves_no_factory() {
        let dir = tempfile::tempdir().unwrap();
        let read_only = SimConfig {
            writable: false,
            ..SimConfig::default()
        };
        let (mut h, _sim) = boot_with(&dir, read_only, Instant::now());
        assert!(h.status().monitor_only);
        h.shutdown();
        drop(h);
        assert!(!exists(&dir, store::FACTORY));

        let (h, _sim) = boot(&dir);
        assert!(!h.status().monitor_only);
        let factory: FactoryFile = file(&dir, store::FACTORY);
        assert_eq!(factory.hardware_id, SIM_ID);
        assert_eq!(factory.values, sim_factory());
    }

    #[test]
    fn start_without_hardware_does_not_block_later_hardware() {
        let dir = tempfile::tempdir().unwrap();
        // What `hardware = "auto"` gives today: no module at all.
        let mut h = Hwd::start(&cfg(&dir), Vec::new(), &NoKernelLog, Instant::now()).unwrap();
        assert!(h.status().monitor_only);
        assert_eq!(h.status().hardware_id, "");
        h.shutdown();
        drop(h);

        let (h, sim) = boot(&dir);
        assert!(!h.status().monitor_only);
        assert!(
            !kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::HardwareChanged { .. }))
        );
        let factory: FactoryFile = file(&dir, store::FACTORY);
        assert_eq!(factory.hardware_id, SIM_ID);
        assert_eq!(factory.values, sim_factory());
        assert_eq!(knob(&h, POWER).factory, 285);
        assert_eq!(sim.value(&k(POWER)), 285);
    }

    #[test]
    fn empty_factory_file_without_hardware_id_counts_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let empty = FactoryFile {
            hardware_id: String::new(),
            values: BTreeMap::new(),
        };
        state(&dir).write_json(store::FACTORY, &empty).unwrap();

        let (h, _sim) = boot(&dir);
        assert!(!h.status().monitor_only);
        let factory: FactoryFile = file(&dir, store::FACTORY);
        assert_eq!(factory.hardware_id, SIM_ID);
        assert_eq!(factory.values, sim_factory());
    }

    #[test]
    fn knobs_missing_from_factory_are_added() {
        let dir = tempfile::tempdir().unwrap();
        // A factory file saved while this hardware exposed no knob.
        let first = FactoryFile {
            hardware_id: SIM_ID.into(),
            values: BTreeMap::new(),
        };
        state(&dir).write_json(store::FACTORY, &first).unwrap();

        let (h, sim) = boot(&dir);
        assert!(!h.status().monitor_only);
        let factory: FactoryFile = file(&dir, store::FACTORY);
        assert_eq!(factory.hardware_id, SIM_ID);
        assert_eq!(factory.values, sim_factory());
        assert_eq!(knob(&h, POWER).factory, 285);
        assert_eq!(sim.value(&k(POWER)), 285);
    }

    /// A module whose knobs are hidden, as when its driver is not writable.
    /// Its hardware id stays the same.
    struct ReadOnly(Box<dyn HwModule>);

    impl HwModule for ReadOnly {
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
            Vec::new()
        }
        fn read_knob(&mut self, _id: &KnobId) -> Result<i32, HwError> {
            Err(HwError::NotWritable)
        }
        fn write_knob(&mut self, _id: &KnobId, _value: i32) -> Result<(), HwError> {
            Err(HwError::NotWritable)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.0.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.0.thermal_limits()
        }
    }

    /// Default simulator with the GPU module's knobs hidden.
    fn gpu_read_only() -> (Vec<Box<dyn HwModule>>, SimHandle) {
        let (mut modules, sim) = build(&SimConfig::default());
        let gpu = modules.pop().expect("gpu module");
        modules.push(Box::new(ReadOnly(gpu)));
        (modules, sim)
    }

    fn new_events_since_restart(dir: &TempDir) -> u64 {
        crate::store::EventLog::open(&state(dir))
            .unwrap()
            .last_seq()
    }

    #[test]
    fn knob_no_longer_exposed_is_left_out_of_boot() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);
        let seq = new_events_since_restart(&dir);

        let (modules, sim) = gpu_read_only();
        let now = Instant::now();
        let mut h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, now).unwrap();
        let new = new_kinds(&h, seq);
        assert!(
            !new.iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. })),
            "{new:?}"
        );
        assert!(!h.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(knob(&h, C3).lkg, -5);
        assert_eq!(h.knobs().len(), 9);
        assert_eq!(h.lkg_applied_at(), Some(now));
        assert_eq!(h.apply_candidate(&[ch(C3, -10)], now), Ok(()));
    }

    #[test]
    fn lkg_equal_to_factory_by_value_is_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, _sim) = gpu_read_only();
        let mut h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate(&[ch(C3, 0)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.shutdown();
        drop(h);
        let saved: BTreeMap<KnobId, i32> = file(&dir, store::LKG);
        assert_eq!(saved.len(), 9);
        assert!(saved.values().all(|&v| v == 0), "{saved:?}");

        // Now every knob is exposed; LKG holds factory values, by value.
        let (h, _sim) = boot(&dir);
        assert_eq!(h.lkg_applied_at(), None);
        drop(h);
        let (h, _sim) = boot(&dir);
        drop(h);
        let (h, _sim) = boot(&dir);
        assert!(!h.status().guard_tripped);
        assert_eq!(file::<GuardFile>(&dir, store::GUARD).quick_crash_count, 0);
    }

    #[test]
    fn boot_overwrites_value_left_on_hardware() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(POWER, 270)], Instant::now())
            .unwrap();
        drop(h);
        // An LKG file that does not mention the GPU knob.
        let partial = BTreeMap::from([(k(C3), -5)]);
        state(&dir).write_json(store::LKG, &partial).unwrap();

        // Only the daemon restarted: the GPU still holds the candidate.
        let (mut modules, sim) = build(&SimConfig::default());
        modules[1].write_knob(&k(POWER), 270).unwrap();
        assert_eq!(sim.value(&k(POWER)), 270);
        let h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();
        assert!(
            kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::CandidateCrashed { .. }))
        );
        assert_eq!(sim.value(&k(POWER)), 285);
        let p = knob(&h, POWER);
        assert_eq!((p.lkg, p.current), (285, 285));
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(knob(&h, C3).lkg, -5);
    }

    /// LKG with the CPU boost override raised to 50 under
    /// `highest_performance`, followed by a clean shutdown.
    fn raised_lkg_then_clean_shutdown(dir: &TempDir) {
        let (mut h, _sim) = boot(dir);
        h.set_goal(Goal::HighestPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(BOOST, 50)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.shutdown();
    }

    fn assert_raised_lkg_snapped(dir: &TempDir) {
        let (h, sim) = boot(dir);
        assert_eq!(h.status().goal, None);
        assert_eq!(sim.value(&k(BOOST)), 0);
        let b = knob(&h, BOOST);
        assert_eq!((b.lkg, b.current, b.effective_max), (0, 0, 0));
        assert_eq!(file::<BTreeMap<KnobId, i32>>(dir, store::LKG)[&k(BOOST)], 0);
        assert!(kinds(&h).contains(&EventKind::LimitsSnappedToFactory {
            knobs: vec![k(BOOST)]
        }));
        assert!(!h.status().monitor_only);
    }

    #[test]
    fn corrupt_goal_snaps_raised_lkg_to_factory() {
        let dir = tempfile::tempdir().unwrap();
        raised_lkg_then_clean_shutdown(&dir);
        fs::write(state(&dir).path(store::GOAL), "{").unwrap();
        assert_raised_lkg_snapped(&dir);
    }

    #[test]
    fn missing_goal_snaps_raised_lkg_to_factory() {
        let dir = tempfile::tempdir().unwrap();
        raised_lkg_then_clean_shutdown(&dir);
        fs::remove_file(state(&dir).path(store::GOAL)).unwrap();
        assert_raised_lkg_snapped(&dir);
    }

    #[test]
    fn highest_performance_goal_keeps_raised_lkg() {
        let dir = tempfile::tempdir().unwrap();
        raised_lkg_then_clean_shutdown(&dir);
        let (h, sim) = boot(&dir);
        assert_eq!(h.status().goal, Some(Goal::HighestPerformance));
        assert_eq!(sim.value(&k(BOOST)), 50);
        assert_eq!(knob(&h, BOOST).lkg, 50);
        assert!(
            !kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::LimitsSnappedToFactory { .. }))
        );
    }

    /// The goal file of an earlier version: what was raised stays raised.
    #[test]
    fn a_goal_file_with_the_former_name_keeps_raised_lkg() {
        let dir = tempfile::tempdir().unwrap();
        raised_lkg_then_clean_shutdown(&dir);
        fs::write(state(&dir).path(store::GOAL), "\"push_limits\"").unwrap();

        let (h, sim) = boot(&dir);

        assert_eq!(h.status().goal, Some(Goal::HighestPerformance));
        assert_eq!(sim.value(&k(BOOST)), 50);
        assert_eq!(knob(&h, BOOST).lkg, 50);
        assert_eq!(
            file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(BOOST)],
            50
        );
        assert!(!kinds(&h).iter().any(|e| matches!(
            e,
            EventKind::LimitsSnappedToFactory { .. } | EventKind::StateCorrupt { .. }
        )));
    }

    /// Every write a [`Recording`] module received, in order.
    type WriteLog = Arc<Mutex<Vec<(KnobId, i32)>>>;

    /// Wraps a module, records every write and fails the next
    /// `fail_next` writes to `BOOST` or `POWER`.
    struct Recording {
        inner: Box<dyn HwModule>,
        writes: WriteLog,
        fail_power: Arc<AtomicU32>,
    }

    impl HwModule for Recording {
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
            self.writes.lock().unwrap().push((id.clone(), value));
            let left = self.fail_power.load(Ordering::SeqCst);
            if (id.as_str() == POWER || id.as_str() == BOOST) && left > 0 {
                self.fail_power.store(left - 1, Ordering::SeqCst);
                return Err(HwError::Device("transient write failure".into()));
            }
            self.inner.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.inner.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.inner.thermal_limits()
        }
    }

    #[test]
    fn tripped_boot_never_writes_raised_lkg() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        h.shutdown();
        drop(h);
        // A crash-looping LKG with a raised limit, a tripped guard and no
        // goal on disk.
        let mut lkg = sim_factory();
        lkg.insert(k(C3), -20);
        lkg.insert(k(POWER), 300);
        state(&dir).write_json(store::LKG, &lkg).unwrap();
        let tripped = GuardFile {
            quick_crash_count: 2,
            tripped: true,
        };
        state(&dir).write_json(store::GUARD, &tripped).unwrap();
        fs::remove_file(state(&dir).path(store::GOAL)).ok();

        let (modules, _sim) = build(&SimConfig::default());
        let writes = WriteLog::default();
        let fail_power = Arc::new(AtomicU32::new(1));
        let modules: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|inner| {
                Box::new(Recording {
                    inner,
                    writes: writes.clone(),
                    fail_power: fail_power.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();
        let h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();

        let factory = sim_factory();
        let writes = writes.lock().unwrap().clone();
        assert!(!writes.is_empty());
        for (id, value) in &writes {
            assert_eq!(*value, factory[id], "{id} written {value}: {writes:?}");
        }
        assert!(h.status().guard_tripped);
        // LKG keeps the crash-looping value until acknowledged; only the
        // raised limit is lowered, on disk too.
        let saved: BTreeMap<KnobId, i32> = file(&dir, store::LKG);
        assert_eq!((saved[&k(C3)], saved[&k(POWER)]), (-20, 285));
        assert!(kinds(&h).contains(&EventKind::LimitsSnappedToFactory {
            knobs: vec![k(POWER)]
        }));
    }

    #[test]
    fn tripped_guard_goal_switch_never_restores_lkg() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.shutdown();
        drop(h);
        // A crash-looping LKG with a raised limit under `highest_performance`,
        // and a tripped guard.
        let mut lkg = sim_factory();
        lkg.insert(k(C3), -20);
        lkg.insert(k(BOOST), 50);
        state(&dir).write_json(store::LKG, &lkg).unwrap();
        let tripped = GuardFile {
            quick_crash_count: 2,
            tripped: true,
        };
        state(&dir).write_json(store::GUARD, &tripped).unwrap();

        let (modules, sim) = build(&SimConfig::default());
        let writes = WriteLog::default();
        let fail_power = Arc::new(AtomicU32::new(0));
        let modules: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|inner| {
                Box::new(Recording {
                    inner,
                    writes: writes.clone(),
                    fail_power: fail_power.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();
        let mut h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();
        assert!(h.status().guard_tripped);
        assert_eq!(h.status().goal, Some(Goal::HighestPerformance));
        writes.lock().unwrap().clear();

        // Leaving highest_performance lowers the boost override; that write
        // fails once, which sends hwd through its recovery.
        fail_power.store(1, Ordering::SeqCst);
        let result = h.set_goal(Goal::CoolQuiet);
        assert!(
            matches!(result, Err(ApiError::Hardware { .. })),
            "{result:?}"
        );

        let factory = sim_factory();
        let writes = writes.lock().unwrap().clone();
        assert!(!writes.is_empty());
        for (id, value) in &writes {
            assert_eq!(*value, factory[id], "{id} written {value}: {writes:?}");
        }
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(sim.value(&k(BOOST)), 0);
        assert!(h.status().guard_tripped);
        assert!(!h.status().monitor_only);
        assert!(!h.lkg_restart_pending);
        assert_eq!(h.lkg_applied_at(), None);
        // LKG is still kept for the user to acknowledge.
        assert_eq!(knob(&h, C3).lkg, -20);
    }

    #[test]
    fn tripped_guard_goal_snap_does_not_certify_unapplied_lkg() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _) = boot(&dir);
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.shutdown();
        drop(h);
        let mut lkg = sim_factory();
        lkg.insert(k(C3), -20);
        lkg.insert(k(BOOST), 50);
        state(&dir).write_json(store::LKG, &lkg).unwrap();
        state(&dir)
            .write_json(
                store::GUARD,
                &GuardFile {
                    quick_crash_count: 2,
                    tripped: true,
                },
            )
            .unwrap();
        let (modules, sim) = build(&SimConfig::default());
        let now = Instant::now();
        let mut h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, now).unwrap();
        assert!(h.status().guard_tripped);
        assert_eq!(sim.value(&k(C3)), 0);
        h.set_goal(Goal::CoolQuiet).unwrap();
        h.tick(now + Duration::from_secs(1));
        h.tick(now + Duration::from_secs(h.cfg.boot_loop_window_s + 2));
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(knob(&h, C3).lkg, -20);
        assert!(!state(&dir).exists(store::LKG_STABLE));
        assert_eq!(h.lkg_applied_at(), None);
    }

    #[test]
    fn stopped_survives_restart_until_goal_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.factory_reset().unwrap();
        h.shutdown();
        drop(h);

        let (mut h, sim) = boot(&dir);
        assert!(h.status().stopped);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], Instant::now()),
            Err(ApiError::Stopped)
        );
        h.set_goal(Goal::CoolPerformance).unwrap();
        assert!(!h.status().stopped);
        h.shutdown();
        drop(h);

        let (mut h, _sim) = boot(&dir);
        assert!(!h.status().stopped);
        assert_eq!(h.apply_candidate(&[ch(C3, -5)], Instant::now()), Ok(()));
    }

    /// Wraps a module and panics on any write once armed, standing in for
    /// the daemon dying in the middle of an operation.
    struct DiesOnWrite {
        inner: Box<dyn HwModule>,
        armed: Arc<AtomicBool>,
    }

    impl HwModule for DiesOnWrite {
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
            assert!(!self.armed.load(Ordering::SeqCst), "simulated crash");
            self.inner.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.inner.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.inner.thermal_limits()
        }
    }

    /// First start on hardware that panics on writes once the returned flag
    /// is set, with a goal set and core 3 promoted to `-5` as LKG.
    fn dying_with_lkg(dir: &TempDir) -> (Hwd, Arc<AtomicBool>) {
        let (modules, _sim) = build(&SimConfig::default());
        let armed = Arc::new(AtomicBool::new(false));
        let modules: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|inner| {
                Box::new(DiesOnWrite {
                    inner,
                    armed: armed.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();
        let mut h = Hwd::start(&cfg(dir), modules, &NoKernelLog, Instant::now()).unwrap();
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        (h, armed)
    }

    /// Lets `h` die at its next hardware write while running `op`.
    fn die_during(mut h: Hwd, armed: &AtomicBool, op: impl FnOnce(&mut Hwd)) {
        armed.store(true, Ordering::SeqCst);
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&mut h)));
        assert!(died.is_err());
    }

    /// Every `CandidateCrashed` event of `h`.
    fn crashed_events(h: &Hwd) -> Vec<EventKind> {
        kinds(h)
            .into_iter()
            .filter(|kind| matches!(kind, EventKind::CandidateCrashed { .. }))
            .collect()
    }

    #[test]
    fn crash_during_factory_reset_boots_to_factory() {
        let dir = tempfile::tempdir().unwrap();
        let (h, armed) = dying_with_lkg(&dir);

        // The daemon dies at the first hardware write of the reset.
        die_during(h, &armed, |h| {
            let _ = h.factory_reset();
        });

        let (h, sim) = boot(&dir);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(knob(&h, C3).lkg, 0);
        assert!(h.status().stopped);
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], 0);
    }

    #[test]
    fn crash_during_factory_reset_blames_only_candidate_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, armed) = dying_with_lkg(&dir);
        // The candidate keeps core 3 at its LKG value and changes core 4.
        h.apply_candidate(&[ch(C4, -5)], Instant::now()).unwrap();

        // The daemon dies at the first hardware write of the reset, after
        // factory values were saved as LKG.
        die_during(h, &armed, |h| {
            let _ = h.factory_reset();
        });

        let (h, _sim) = boot(&dir);
        let failures = failures_of(&dir);
        assert_eq!(failures, BTreeMap::from([(k(C4), vec![-5])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C4), -5)])
            }]
        );
    }

    #[test]
    fn crash_after_lkg_fell_back_to_factory_blames_only_candidate_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C4, -5)], Instant::now()).unwrap();
        // Restoring LKG failed, so factory values were put on the hardware
        // and saved as LKG. The daemon dies before the candidate marker is
        // removed.
        let failed = [WriteFailure::Hardware("writing failed".into())];
        assert!(h.fall_back_to_factory(&failed).is_err());
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], 0);
        assert!(exists(&dir, store::CANDIDATE));
        drop(h);

        let (h, _sim) = boot(&dir);
        let failures = failures_of(&dir);
        assert_eq!(failures, BTreeMap::from([(k(C4), vec![-5])]));
        assert_eq!(
            crashed_events(&h),
            vec![EventKind::CandidateCrashed {
                values: BTreeMap::from([(k(C4), -5)])
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_candidate_marker_fails_start() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);
        // A link to itself cannot be checked: looking it up fails with a
        // loop error rather than "not found".
        let marker = state(&dir).path(store::CANDIDATE);
        std::os::unix::fs::symlink(&marker, &marker).unwrap();

        let (modules, sim) = build(&SimConfig::default());
        let Err(err) = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()) else {
            panic!("start went on without knowing whether a candidate was active");
        };
        assert!(matches!(err, StartError::Io(_)), "{err:?}");
        // Nothing was written: LKG (-5) did not reach the hardware.
        assert_eq!(sim.value(&k(C3)), 0);
    }

    #[test]
    fn hidden_module_after_crash_records_only_candidate_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.apply_candidate(&[ch(C3, -10)], Instant::now()).unwrap();
        drop(h);

        let (modules, _sim) = gpu_read_only();
        let h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();
        let failures = failures_of(&dir);
        assert_eq!(failures, BTreeMap::from([(k(C3), vec![-10])]));
        assert!(kinds(&h).contains(&EventKind::CandidateCrashed {
            values: BTreeMap::from([(k(C3), -10)])
        }));
    }

    #[test]
    fn duplicate_knob_fails_start() {
        let dir = tempfile::tempdir().unwrap();
        let (mut modules, _) = build(&SimConfig::default());
        let (more, _) = build(&SimConfig {
            gpu: false,
            ..SimConfig::default()
        });
        modules.extend(more);
        let Err(err) = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()) else {
            panic!("a knob exposed twice was accepted");
        };
        assert!(
            matches!(err, StartError::DuplicateKnob(ref id) if id.as_str() == "cpu.co.core0"),
            "{err:?}"
        );
    }

    /// Kernel log that returns a fixed scan result.
    struct FakeKernelLog(Result<Option<BootScan>, PlatformError>);

    impl KernelLog for FakeKernelLog {
        fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
            self.0.clone()
        }

        fn errors_since(&self, _since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError> {
            Ok(vec![])
        }
    }

    fn kernel_error(kind: KernelErrorKind, line: &str) -> KernelError {
        KernelError {
            kind,
            at_unix_ms: 1,
            line: line.into(),
            cpu: None,
        }
    }

    fn scan(boot_id: &str, errors: Vec<KernelError>) -> FakeKernelLog {
        FakeKernelLog(Ok(Some(BootScan {
            boot_id: boot_id.into(),
            errors,
        })))
    }

    fn start_with_log(dir: &TempDir, log: &dyn KernelLog) -> Hwd {
        let (modules, _sim) = build(&SimConfig::default());
        Hwd::start(&cfg(dir), modules, log, Instant::now()).expect("hwd starts")
    }

    fn kernel_events(h: &Hwd) -> Vec<EventKind> {
        h.events_since(0)
            .into_iter()
            .map(|e| e.kind)
            .filter(|k| matches!(k, EventKind::KernelErrorsInPreviousBoot { .. }))
            .collect()
    }

    #[test]
    fn previous_boot_errors_logged_as_event() {
        let dir = tempfile::tempdir().unwrap();
        let mut errors = vec![kernel_error(KernelErrorKind::Mce, "mce line")];
        for n in 0..2 {
            errors.push(kernel_error(
                KernelErrorKind::NvidiaXid { xid: Some(79) },
                &format!("xid line {n}"),
            ));
        }
        for n in 0..6 {
            errors.push(kernel_error(KernelErrorKind::Mce, &format!("more {n}")));
        }
        let h = start_with_log(&dir, &scan("boot-a", errors));
        let events = kernel_events(&h);
        let [
            EventKind::KernelErrorsInPreviousBoot {
                mce,
                nvidia_xid,
                samples,
            },
        ] = events.as_slice()
        else {
            panic!("expected one event: {events:?}");
        };
        assert_eq!((*mce, *nvidia_xid), (7, 2));
        assert_eq!(
            samples,
            &["mce line", "xid line 0", "xid line 1", "more 0", "more 1"]
        );
        assert!(events[0].is_mandatory_consult());
        let saved: KernelScanFile = match state(&dir).read_json(store::KERNEL_SCAN) {
            ReadOutcome::Ok(f) => f,
            _ => panic!("kernel_scan.json is missing"),
        };
        assert_eq!(saved.boot_id, "boot-a");
    }

    #[test]
    fn counts_mce_and_xid_separately() {
        let dir = tempfile::tempdir().unwrap();
        let errors = vec![
            kernel_error(KernelErrorKind::Mce, "m"),
            kernel_error(KernelErrorKind::NvidiaXid { xid: None }, "x1"),
            kernel_error(KernelErrorKind::NvidiaXid { xid: Some(13) }, "x2"),
        ];
        let h = start_with_log(&dir, &scan("boot-a", errors));
        assert!(matches!(
            kernel_events(&h).as_slice(),
            [EventKind::KernelErrorsInPreviousBoot {
                mce: 1,
                nvidia_xid: 2,
                ..
            }]
        ));
    }

    #[test]
    fn same_previous_boot_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let log = scan("boot-a", vec![kernel_error(KernelErrorKind::Mce, "m")]);
        drop(start_with_log(&dir, &log));
        let h = start_with_log(&dir, &log);
        assert_eq!(kernel_events(&h).len(), 1);
    }

    #[test]
    fn new_previous_boot_is_reported_again() {
        let dir = tempfile::tempdir().unwrap();
        let errors = vec![kernel_error(KernelErrorKind::Mce, "m")];
        drop(start_with_log(&dir, &scan("boot-a", errors.clone())));
        let h = start_with_log(&dir, &scan("boot-b", errors));
        assert_eq!(kernel_events(&h).len(), 2);
    }

    #[test]
    fn clean_previous_boot_only_saves_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let h = start_with_log(&dir, &scan("boot-a", Vec::new()));
        assert!(kernel_events(&h).is_empty());
        assert!(state(&dir).exists(store::KERNEL_SCAN));
    }

    #[test]
    fn unreadable_scan_file_reports_again() {
        let dir = tempfile::tempdir().unwrap();
        let log = scan("boot-a", vec![kernel_error(KernelErrorKind::Mce, "m")]);
        drop(start_with_log(&dir, &log));
        fs::write(state(&dir).path(store::KERNEL_SCAN), "{not json").unwrap();
        let h = start_with_log(&dir, &log);
        assert_eq!(kernel_events(&h).len(), 2);
    }

    #[test]
    fn scan_failure_does_not_stop_start() {
        let dir = tempfile::tempdir().unwrap();
        let log = FakeKernelLog(Err(PlatformError::Io("journal unreadable".into())));
        let h = start_with_log(&dir, &log);
        assert!(kernel_events(&h).is_empty());
        assert!(!state(&dir).exists(store::KERNEL_SCAN));
    }

    #[test]
    fn no_previous_boot_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let h = start_with_log(&dir, &NoKernelLog);
        assert!(kernel_events(&h).is_empty());
        assert!(!state(&dir).exists(store::KERNEL_SCAN));
    }

    struct BootIdLog(Option<String>);

    impl KernelLog for BootIdLog {
        fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
            Ok(None)
        }

        fn errors_since(&self, _since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError> {
            Ok(vec![])
        }

        fn boot_id(&self) -> Option<String> {
            self.0.clone()
        }
    }

    struct FakeHw {
        id: String,
        real: bool,
        specs: Vec<KnobSpec>,
        values: Arc<Mutex<BTreeMap<KnobId, i32>>>,
        writes: WriteLog,
    }

    impl FakeHw {
        fn new(
            id: &str,
            real: bool,
            knobs: Vec<(KnobSpec, i32)>,
        ) -> (Self, Arc<Mutex<BTreeMap<KnobId, i32>>>, WriteLog) {
            let mut specs = Vec::with_capacity(knobs.len());
            let mut map = BTreeMap::new();
            for (spec, val) in knobs {
                map.insert(spec.id.clone(), val);
                specs.push(spec);
            }
            let values = Arc::new(Mutex::new(map));
            let writes = WriteLog::default();
            let hw = Self {
                id: id.into(),
                real,
                specs,
                values: values.clone(),
                writes: writes.clone(),
            };
            (hw, values, writes)
        }
    }

    impl HwModule for FakeHw {
        fn name(&self) -> &str {
            &self.id
        }
        fn hardware_id(&self) -> String {
            self.id.clone()
        }
        fn real_hardware(&self) -> bool {
            self.real
        }
        fn writable(&self) -> bool {
            !self.specs.is_empty()
        }
        fn knobs(&self) -> Vec<KnobSpec> {
            self.specs.clone()
        }
        fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
            self.values
                .lock()
                .unwrap()
                .get(id)
                .copied()
                .ok_or_else(|| HwError::UnknownKnob(id.clone()))
        }
        fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
            if !self.specs.iter().any(|s| &s.id == id) {
                return Err(HwError::UnknownKnob(id.clone()));
            }
            self.writes.lock().unwrap().push((id.clone(), value));
            self.values.lock().unwrap().insert(id.clone(), value);
            Ok(())
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            Ok(Vec::new())
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            Vec::new()
        }
    }

    fn real_cfg(dir: &TempDir) -> HwdConfig {
        HwdConfig {
            runtime_dir: dir.path().join("run"),
            ..cfg(dir)
        }
    }

    fn write_consent(dir: &TempDir) {
        let consent = store::ConsentFile {
            text_version: aituner_schema::RISK_TEXT_VERSION,
            accepted_at_unix_ms: 1_700_000_000_000,
        };
        state(dir).write_json(store::CONSENT, &consent).unwrap();
    }

    fn ppt_spec() -> KnobSpec {
        KnobSpec {
            id: k("cpu.ppt_w"),
            unit: aituner_schema::Unit::Watt,
            step: 1,
            hw_min: 45,
            hw_max: 1000,
            safe_min: 45,
            safe_max: 1000,
            max_delta_per_change: 30,
            stable_direction: aituner_schema::Direction::Decrease,
            min_margin_steps: 1,
            above_factory_requires_highest_performance: false,
            never_above_factory: true,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }
    }

    fn co_spec(id: &str) -> KnobSpec {
        KnobSpec {
            id: k(id),
            unit: aituner_schema::Unit::Step,
            step: 1,
            hw_min: -50,
            hw_max: 30,
            safe_min: -40,
            safe_max: 10,
            max_delta_per_change: 5,
            stable_direction: aituner_schema::Direction::Increase,
            min_margin_steps: 3,
            above_factory_requires_highest_performance: false,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }
    }

    #[test]
    fn factory_outside_safe_range_hides_knob() {
        let dir = tempfile::tempdir().unwrap();
        let mut values = sim_factory();
        values.insert(k(C3), -45);
        let saved = FactoryFile {
            hardware_id: SIM_ID.into(),
            values,
        };
        state(&dir).write_json(store::FACTORY, &saved).unwrap();

        let (modules, _sim) = build(&SimConfig::default());
        let writes = WriteLog::default();
        let fail_power = Arc::new(AtomicU32::new(0));
        let modules: Vec<Box<dyn HwModule>> = modules
            .into_iter()
            .map(|inner| {
                Box::new(Recording {
                    inner,
                    writes: writes.clone(),
                    fail_power: fail_power.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();
        let mut h = Hwd::start(&cfg(&dir), modules, &NoKernelLog, Instant::now()).unwrap();

        assert!(!h.knobs().iter().any(|s| s.spec.id == k(C3)));
        assert!(kinds(&h).contains(&EventKind::FactoryOutOfRange {
            knob: k(C3),
            factory: -45,
            min: -40,
            max: 10,
        }));
        assert_eq!(file::<FactoryFile>(&dir, store::FACTORY), saved);
        assert!(
            !writes.lock().unwrap().iter().any(|(id, _)| id == &k(C3)),
            "boot wrote hidden knob: {:?}",
            writes.lock().unwrap()
        );
        writes.lock().unwrap().clear();
        h.factory_reset().unwrap();
        assert!(
            !writes.lock().unwrap().iter().any(|(id, _)| id == &k(C3)),
            "factory_reset wrote hidden knob: {:?}",
            writes.lock().unwrap()
        );

        // When no writable knob remains, monitor-only is entered with NoWritableKnob.
        let single_dir = tempfile::tempdir().unwrap();
        let (hw, _vals, single_writes) = FakeHw::new("single", false, vec![(co_spec(C3), 35)]);
        let h_single = Hwd::start(
            &cfg(&single_dir),
            vec![Box::new(hw)],
            &NoKernelLog,
            Instant::now(),
        )
        .unwrap();
        assert!(h_single.status().monitor_only);
        assert!(h_single.knobs().is_empty());
        assert!(single_writes.lock().unwrap().is_empty());
        assert!(kinds(&h_single).contains(&EventKind::FactoryOutOfRange {
            knob: k(C3),
            factory: 35,
            min: -40,
            max: 10,
        }));
    }

    #[test]
    fn hidden_knob_keeps_others_tunable() {
        let dir = tempfile::tempdir().unwrap();
        let mut values = sim_factory();
        values.insert(k(C3), -45);
        let saved = FactoryFile {
            hardware_id: SIM_ID.into(),
            values,
        };
        state(&dir).write_json(store::FACTORY, &saved).unwrap();

        let (mut h, sim) = boot(&dir);
        assert!(!h.status().monitor_only);
        assert_eq!(h.knobs().len(), 10);
        assert!(kinds(&h).contains(&EventKind::FactoryOutOfRange {
            knob: k(C3),
            factory: -45,
            min: -40,
            max: 10,
        }));

        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(C4, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        assert_eq!(sim.value(&k(C4)), -5);
        assert_eq!(
            h.apply_candidate(&[ch(C3, -5)], now),
            Err(ApiError::UnknownKnob { knob: k(C3) })
        );
    }

    #[test]
    fn lkg_outside_safe_range_resets_to_factory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        h.shutdown();
        drop(h);

        let mut bad_lkg = sim_factory();
        bad_lkg.insert(k(C3), -45);
        state(&dir).write_json(store::LKG, &bad_lkg).unwrap();

        let (h, sim) = boot(&dir);
        assert!(kinds(&h).contains(&EventKind::LkgOutOfRange {
            knob: k(C3),
            lkg: -45,
        }));
        assert_eq!(knob(&h, C3).lkg, 0);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], 0);
    }

    #[test]
    fn lkg_off_step_resets_to_factory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = boot(&dir);
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.shutdown();
        drop(h);

        let mut bad_lkg = sim_factory();
        bad_lkg.insert(k(BOOST), 30);
        state(&dir).write_json(store::LKG, &bad_lkg).unwrap();

        let (h, sim) = boot(&dir);
        assert!(kinds(&h).contains(&EventKind::LkgOutOfRange {
            knob: k(BOOST),
            lkg: 30,
        }));
        assert_eq!(knob(&h, BOOST).lkg, 0);
        assert_eq!(sim.value(&k(BOOST)), 0);
        assert_eq!(
            file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(BOOST)],
            0
        );
    }

    #[test]
    fn capture_refused_after_write_this_boot() {
        let dir = tempfile::tempdir().unwrap();
        let marker = store::BootFile {
            boot_id: "boot-1".into(),
            values: BTreeMap::from([(k("cpu.ppt_w"), 1000)]),
        };
        state(&dir).write_json(store::BOOT, &marker).unwrap();

        let (hw, _vals, writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 800)]);
        let h = Hwd::start(
            &real_cfg(&dir),
            vec![Box::new(hw)],
            &BootIdLog(Some("boot-1".into())),
            Instant::now(),
        )
        .unwrap();

        assert!(h.status().monitor_only);
        assert!(!exists(&dir, store::FACTORY));
        assert!(writes.lock().unwrap().is_empty());
        assert!(kinds(&h).contains(&EventKind::RestartNeeded {
            reason: "factory unknown after a write this boot".into(),
        }));
    }

    #[test]
    fn boot_values_written_once_before_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);
        let (hw, _vals, writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 1000)]);
        let mut h = Hwd::start(
            &cfg,
            vec![Box::new(hw)],
            &BootIdLog(Some("boot-1".into())),
            Instant::now(),
        )
        .unwrap();

        assert!(!writes.lock().unwrap().is_empty());
        let expected = store::BootFile {
            boot_id: "boot-1".into(),
            values: BTreeMap::from([(k("cpu.ppt_w"), 1000)]),
        };
        assert_eq!(file::<store::BootFile>(&dir, store::BOOT), expected);
        let run_boot: store::BootFile =
            serde_json::from_slice(&fs::read(cfg.runtime_dir.join(store::BOOT)).unwrap()).unwrap();
        assert_eq!(run_boot, expected);

        h.set_goal(Goal::CoolQuiet).unwrap();
        h.apply_candidate(&[ch("cpu.ppt_w", 950)], Instant::now())
            .unwrap();
        assert_eq!(file::<store::BootFile>(&dir, store::BOOT), expected);
        let run_boot_after: store::BootFile =
            serde_json::from_slice(&fs::read(cfg.runtime_dir.join(store::BOOT)).unwrap()).unwrap();
        assert_eq!(run_boot_after, expected);
    }

    #[test]
    fn service_restart_keeps_boot_values() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);
        let log = BootIdLog(Some("boot-1".into()));

        let (hw, vals, _writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 1000)]);
        let mut h = Hwd::start(&cfg, vec![Box::new(hw)], &log, Instant::now()).unwrap();
        h.set_goal(Goal::CoolQuiet).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch("cpu.ppt_w", 970)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.shutdown();
        drop(h);
        assert_eq!(vals.lock().unwrap()[&k("cpu.ppt_w")], 970);

        fs::remove_dir_all(&cfg.runtime_dir).unwrap();

        let hw2 = FakeHw {
            id: "real-ryzen".into(),
            real: true,
            specs: vec![ppt_spec()],
            values: vals,
            writes: WriteLog::default(),
        };
        let h2 = Hwd::start(&cfg, vec![Box::new(hw2)], &log, Instant::now()).unwrap();
        assert!(
            !kinds(&h2)
                .iter()
                .any(|e| matches!(e, EventKind::BiosLimitLowered { .. })),
            "{:?}",
            kinds(&h2)
        );
        assert_eq!(knob(&h2, "cpu.ppt_w").factory, 1000);
    }

    #[test]
    fn state_dir_loss_still_refuses_capture() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);
        let log = BootIdLog(None);

        let (hw, vals, _writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 1000)]);
        let mut h = Hwd::start(&cfg, vec![Box::new(hw)], &log, Instant::now()).unwrap();
        h.shutdown();
        drop(h);

        fs::remove_dir_all(&cfg.state_dir).unwrap();

        let writes2 = WriteLog::default();
        let hw2 = FakeHw {
            id: "real-ryzen".into(),
            real: true,
            specs: vec![ppt_spec()],
            values: vals,
            writes: writes2.clone(),
        };
        let h2 = Hwd::start(&cfg, vec![Box::new(hw2)], &log, Instant::now()).unwrap();
        assert!(h2.status().monitor_only);
        assert!(!exists(&dir, store::FACTORY));
        assert!(writes2.lock().unwrap().is_empty());
        assert!(kinds(&h2).contains(&EventKind::RestartNeeded {
            reason: "factory unknown after a write this boot".into(),
        }));
    }

    #[test]
    fn stale_boot_id_marker_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);
        let stale = store::BootFile {
            boot_id: "old-boot".into(),
            values: BTreeMap::from([(k("cpu.ppt_w"), 1000)]),
        };
        state(&dir).write_json(store::BOOT, &stale).unwrap();
        fs::create_dir_all(&cfg.runtime_dir).unwrap();
        fs::write(
            cfg.runtime_dir.join(store::BOOT),
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();

        let (hw, _vals, _writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 800)]);
        let h = Hwd::start(
            &cfg,
            vec![Box::new(hw)],
            &BootIdLog(Some("new-boot".into())),
            Instant::now(),
        )
        .unwrap();
        assert!(!h.status().monitor_only);
        let expected = store::BootFile {
            boot_id: "new-boot".into(),
            values: BTreeMap::from([(k("cpu.ppt_w"), 800)]),
        };
        assert_eq!(file::<store::BootFile>(&dir, store::BOOT), expected);
        let run_boot: store::BootFile =
            serde_json::from_slice(&fs::read(cfg.runtime_dir.join(store::BOOT)).unwrap()).unwrap();
        assert_eq!(run_boot, expected);
        assert_eq!(knob(&h, "cpu.ppt_w").factory, 800);
    }

    #[test]
    fn boot_marker_unwritable_blocks_writes() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);
        fs::create_dir_all(&cfg.state_dir).unwrap();
        fs::create_dir(cfg.state_dir.join("boot.json.tmp")).unwrap();

        let (hw, _vals, writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 1000)]);
        let mut h = Hwd::start(
            &cfg,
            vec![Box::new(hw)],
            &BootIdLog(Some("boot-1".into())),
            Instant::now(),
        )
        .unwrap();
        assert!(
            writes.lock().unwrap().is_empty(),
            "writes were not blocked: {:?}",
            writes.lock().unwrap()
        );
        assert!(h.factory_reset().is_err());
        assert!(writes.lock().unwrap().is_empty());

        // When only runtime_dir cannot be written, state_dir succeeds and writes proceed.
        let dir2 = tempfile::tempdir().unwrap();
        let cfg2 = real_cfg(&dir2);
        write_consent(&dir2);
        fs::write(&cfg2.runtime_dir, "not a directory").unwrap();
        let (hw2, _vals2, writes2) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 1000)]);
        let h2 = Hwd::start(
            &cfg2,
            vec![Box::new(hw2)],
            &BootIdLog(Some("boot-1".into())),
            Instant::now(),
        )
        .unwrap();
        assert!(!h2.status().monitor_only);
        assert!(!writes2.lock().unwrap().is_empty());
        assert!(exists(&dir2, store::BOOT));
    }

    #[test]
    fn new_knob_added_to_boot_values_without_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);
        let log = BootIdLog(Some("boot-1".into()));

        let (hw, vals, _writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 1000)]);
        let mut h = Hwd::start(&cfg, vec![Box::new(hw)], &log, Instant::now()).unwrap();
        h.set_goal(Goal::CoolQuiet).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch("cpu.ppt_w", 970)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.shutdown();
        drop(h);
        assert_eq!(vals.lock().unwrap()[&k("cpu.ppt_w")], 970);

        vals.lock().unwrap().insert(k(C3), -5);
        let hw2 = FakeHw {
            id: "real-ryzen".into(),
            real: true,
            specs: vec![ppt_spec(), co_spec(C3)],
            values: vals,
            writes: WriteLog::default(),
        };
        let _h2 = Hwd::start(&cfg, vec![Box::new(hw2)], &log, Instant::now()).unwrap();
        let expected = store::BootFile {
            boot_id: "boot-1".into(),
            values: BTreeMap::from([(k("cpu.ppt_w"), 1000), (k(C3), -5)]),
        };
        assert_eq!(file::<store::BootFile>(&dir, store::BOOT), expected);
        let run_boot: store::BootFile =
            serde_json::from_slice(&fs::read(cfg.runtime_dir.join(store::BOOT)).unwrap()).unwrap();
        assert_eq!(run_boot, expected);
    }

    /// A boost knob that the first start of a boot did not offer is read
    /// fresh by a later start of that boot: a lowered BIOS limit is seen then.
    #[test]
    fn bios_lowered_boost_is_seen_when_the_knob_first_appears_later_in_the_boot() {
        let boost = || KnobSpec {
            id: k("cpu.boost_limit_mhz"),
            unit: aituner_schema::Unit::Mhz,
            step: 25,
            hw_min: 2000,
            hw_max: 6500,
            safe_min: 3000,
            safe_max: 6500,
            max_delta_per_change: 25,
            stable_direction: aituner_schema::Direction::Decrease,
            min_margin_steps: 2,
            above_factory_requires_highest_performance: true,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
            readback: true,
        };
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);
        let start =
            |specs: Vec<KnobSpec>, values: &Arc<Mutex<BTreeMap<KnobId, i32>>>, boot: &str| {
                let hw = FakeHw {
                    id: "real-ryzen".into(),
                    real: true,
                    specs,
                    values: values.clone(),
                    writes: WriteLog::default(),
                };
                let log = BootIdLog(Some(boot.into()));
                Hwd::start(&cfg, vec![Box::new(hw)], &log, Instant::now()).unwrap()
            };

        let (_, values, _) = FakeHw::new(
            "real-ryzen",
            true,
            vec![(ppt_spec(), 1000), (boost(), 5750)],
        );
        let mut h = start(vec![ppt_spec(), boost()], &values, "boot-1");
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.apply_candidate(&[ch("cpu.ppt_w", 970)], Instant::now())
            .unwrap();
        h.promote_candidate(Instant::now()).unwrap();
        h.shutdown();
        drop(h);

        // Boot 2: the BIOS limit is lowered, and the knob is not offered.
        values
            .lock()
            .unwrap()
            .insert(k("cpu.boost_limit_mhz"), 5550);
        values.lock().unwrap().insert(k("cpu.ppt_w"), 1000);
        start(vec![ppt_spec()], &values, "boot-2").shutdown();

        let h = start(vec![ppt_spec(), boost()], &values, "boot-2");
        assert_eq!(values.lock().unwrap()[&k("cpu.boost_limit_mhz")], 5550);
        assert_eq!(knob(&h, "cpu.boost_limit_mhz").lkg, 5550);
    }

    #[test]
    fn bios_lowered_after_capture_is_not_raised() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        write_consent(&dir);

        let (hw, vals, _writes) = FakeHw::new("real-ryzen", true, vec![(ppt_spec(), 1000)]);
        let mut h = Hwd::start(
            &cfg,
            vec![Box::new(hw)],
            &BootIdLog(Some("boot-1".into())),
            Instant::now(),
        )
        .unwrap();
        h.set_goal(Goal::HighestPerformance).unwrap();
        h.shutdown();
        drop(h);

        // Next boot: BIOS lowered PPT to 200.
        vals.lock().unwrap().insert(k("cpu.ppt_w"), 200);
        let hw2 = FakeHw {
            id: "real-ryzen".into(),
            real: true,
            specs: vec![ppt_spec()],
            values: vals.clone(),
            writes: WriteLog::default(),
        };
        let mut h2 = Hwd::start(
            &cfg,
            vec![Box::new(hw2)],
            &BootIdLog(Some("boot-2".into())),
            Instant::now(),
        )
        .unwrap();

        assert!(kinds(&h2).contains(&EventKind::BiosLimitLowered {
            knob: k("cpu.ppt_w"),
            factory: 1000,
            now: 200,
        }));
        let state_ppt = knob(&h2, "cpu.ppt_w");
        assert_eq!(state_ppt.factory, 200);
        assert_eq!(state_ppt.effective_max, 200);
        assert_eq!(
            h2.apply_candidate(&[ch("cpu.ppt_w", 201)], Instant::now()),
            Err(ApiError::KnobRejected {
                knob: k("cpu.ppt_w"),
                rejection: Rejection::NeverAboveFactory { factory: 200 },
            })
        );
        h2.factory_reset().unwrap();
        assert_eq!(vals.lock().unwrap()[&k("cpu.ppt_w")], 200);
        assert_eq!(
            file::<FactoryFile>(&dir, store::FACTORY).values[&k("cpu.ppt_w")],
            1000
        );
    }

    #[test]
    fn simulator_writes_no_boot_marker() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = real_cfg(&dir);
        let (modules, _sim) = build(&SimConfig::default());
        let mut h = Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).unwrap();
        h.set_goal(Goal::CoolPerformance).unwrap();
        let now = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.shutdown();

        assert!(!exists(&dir, store::BOOT));
        assert!(!cfg.runtime_dir.join(store::BOOT).exists());
    }

    /// Wraps a module so every `write_knob` returns `HwError::NotReady` while
    /// `not_ready` is true, and can optionally ignore writes on a specific knob
    /// when `ignore_active` is true.
    struct FlakyOnBoot {
        inner: Box<dyn HwModule>,
        not_ready: Arc<AtomicBool>,
        ignore_knob: Option<(KnobId, Arc<AtomicBool>)>,
    }

    impl HwModule for FlakyOnBoot {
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
            if self.not_ready.load(Ordering::SeqCst) {
                return Err(HwError::NotReady("device busy".into()));
            }
            if let Some((ref target, ref active)) = self.ignore_knob
                && active.load(Ordering::SeqCst)
                && target == id
            {
                return Ok(());
            }
            self.inner.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            self.inner.telemetry()
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.inner.thermal_limits()
        }
    }

    fn wrap_flaky(
        modules: Vec<Box<dyn HwModule>>,
        not_ready: Arc<AtomicBool>,
        ignore_knob: Option<(KnobId, Arc<AtomicBool>)>,
    ) -> Vec<Box<dyn HwModule>> {
        modules
            .into_iter()
            .map(|inner| {
                Box::new(FlakyOnBoot {
                    inner,
                    not_ready: not_ready.clone(),
                    ignore_knob: ignore_knob.clone(),
                }) as Box<dyn HwModule>
            })
            .collect()
    }

    #[test]
    fn boot_not_ready_keeps_lkg_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, _sim) = with_lkg(&dir);
        h.shutdown();
        drop(h);

        let (modules, sim) = build(&SimConfig::default());
        let not_ready = Arc::new(AtomicBool::new(true));
        let wrapped = wrap_flaky(modules, not_ready.clone(), None);
        let t0 = Instant::now();
        let mut h = Hwd::start(&cfg(&dir), wrapped, &NoKernelLog, t0).unwrap();

        assert!(h.reapply_pending());
        assert!(!h.status().monitor_only);
        assert_eq!(knob(&h, C3).lkg, -5);
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], -5);
        assert_eq!(h.lkg_applied_at(), None);
        assert!(
            !kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. }))
        );
        assert!(matches!(
            h.apply_candidate(&[ch(C4, -5)], t0),
            Err(ApiError::Hardware { .. })
        ));

        not_ready.store(false, Ordering::SeqCst);
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(h.reapply(t1, false), crate::core::ReapplyOutcome::Done);
        assert!(!h.reapply_pending());
        assert!(!h.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(h.lkg_applied_at(), Some(t1));
        assert_eq!(h.apply_candidate(&[ch(C4, -5)], t1), Ok(()));
    }

    #[test]
    fn tripped_guard_not_ready_is_not_monitor_only() {
        let dir = tempfile::tempdir().unwrap();
        let (h, _sim) = with_lkg(&dir);
        drop(h);
        let tripped = GuardFile {
            quick_crash_count: 2,
            tripped: true,
        };
        state(&dir).write_json(store::GUARD, &tripped).unwrap();

        let (modules, sim) = build(&SimConfig::default());
        let not_ready = Arc::new(AtomicBool::new(true));
        let wrapped = wrap_flaky(modules, not_ready.clone(), None);
        let t0 = Instant::now();
        let mut h = Hwd::start(&cfg(&dir), wrapped, &NoKernelLog, t0).unwrap();

        assert!(h.status().guard_tripped);
        assert!(h.reapply_pending());
        assert!(!h.status().monitor_only);
        assert_eq!(knob(&h, C3).lkg, -5);
        assert!(
            !kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. }))
        );

        not_ready.store(false, Ordering::SeqCst);
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(h.reapply(t1, false), crate::core::ReapplyOutcome::Done);
        assert!(!h.reapply_pending());
        assert!(!h.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(h.lkg_applied_at(), None);
    }

    #[test]
    fn resume_retries_while_not_ready_and_keeps_lkg() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, sim) = build(&SimConfig::default());
        let not_ready = Arc::new(AtomicBool::new(false));
        let wrapped = wrap_flaky(modules, not_ready.clone(), None);
        let t0 = Instant::now();
        let mut h = Hwd::start(&cfg(&dir), wrapped, &NoKernelLog, t0).unwrap();
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();

        h.prepare_for_sleep();
        sim.reset_to_factory();
        not_ready.store(true, Ordering::SeqCst);

        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(
            h.resume_after_sleep(t1),
            crate::core::ReapplyOutcome::RetryLater
        );
        assert!(h.reapply_pending());
        assert!(!h.sleeping());
        assert!(!h.status().monitor_only);
        assert_eq!(knob(&h, C3).lkg, -5);
        assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG)[&k(C3)], -5);
        assert_eq!(h.lkg_applied_at(), None);
        assert!(
            !kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. }))
        );
        assert!(matches!(
            h.apply_candidate(&[ch(C4, -5)], t1),
            Err(ApiError::Hardware { .. })
        ));

        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(
            h.reapply(t2, false),
            crate::core::ReapplyOutcome::RetryLater
        );
        assert!(h.reapply_pending());
        assert!(!h.status().monitor_only);

        not_ready.store(false, Ordering::SeqCst);
        let t3 = t2 + Duration::from_secs(3);
        assert_eq!(h.reapply(t3, false), crate::core::ReapplyOutcome::Done);
        assert!(!h.reapply_pending());
        assert!(!h.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(h.lkg_applied_at(), Some(t3));
        assert_eq!(h.apply_candidate(&[ch(C4, -5)], t3), Ok(()));
    }

    #[test]
    fn resume_gives_up_after_last_try() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, _sim) = build(&SimConfig::default());
        let not_ready = Arc::new(AtomicBool::new(false));
        let wrapped = wrap_flaky(modules, not_ready.clone(), None);
        let t0 = Instant::now();
        let mut h = Hwd::start(&cfg(&dir), wrapped, &NoKernelLog, t0).unwrap();
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();

        h.prepare_for_sleep();
        not_ready.store(true, Ordering::SeqCst);
        let t1 = t0 + Duration::from_secs(5);
        assert_eq!(
            h.resume_after_sleep(t1),
            crate::core::ReapplyOutcome::RetryLater
        );
        assert!(h.reapply_pending());

        let t2 = t1 + Duration::from_secs(10);
        assert_eq!(h.reapply(t2, true), crate::core::ReapplyOutcome::Done);
        assert!(!h.reapply_pending());
        assert!(h.status().monitor_only);
        assert_eq!(h.lkg_applied_at(), None);
        assert!(
            kinds(&h)
                .iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. }))
        );
    }

    #[test]
    fn resume_mismatch_does_not_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (modules, sim) = build(&SimConfig::default());
        let not_ready = Arc::new(AtomicBool::new(false));
        let ignore_c3 = Arc::new(AtomicBool::new(false));
        let wrapped = wrap_flaky(modules, not_ready, Some((k(C3), ignore_c3.clone())));
        let t0 = Instant::now();
        let mut h = Hwd::start(&cfg(&dir), wrapped, &NoKernelLog, t0).unwrap();
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();

        h.prepare_for_sleep();
        sim.reset_to_factory();
        ignore_c3.store(true, Ordering::SeqCst);
        let seq = h.status().last_event_seq;
        let t1 = t0 + Duration::from_secs(5);
        assert_eq!(h.resume_after_sleep(t1), crate::core::ReapplyOutcome::Done);
        assert!(!h.reapply_pending());
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(knob(&h, C3).lkg, 0);
        let new = new_kinds(&h, seq);
        assert!(new.contains(&EventKind::ReadbackMismatch {
            knob: k(C3),
            wrote: -5,
            read: 0,
        }));
        assert!(
            new.iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. }))
        );
    }

    #[test]
    fn start_rotates_events_using_config_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = cfg(&dir);
        config.event_log_max_bytes = 4096;
        let (modules, _sim) = build(&SimConfig::default());
        let t0 = Instant::now();
        let mut h = Hwd::start(&config, modules, &NoKernelLog, t0).unwrap();
        h.set_goal(Goal::CoolPerformance).unwrap();

        // Generate enough events via candidate apply/revert to exceed 4096 bytes.
        for i in 0..40 {
            let val = if i % 2 == 0 { -4 } else { -5 };
            h.apply_candidate(&[ch(C3, val)], t0).unwrap();
            h.revert_to_lkg(RevertReason::Requested).unwrap();
        }
        let seq_before_restart = h.status().last_event_seq;
        assert!(dir.path().join("state").join(store::EVENTS_OLD).exists());
        assert!(
            fs::metadata(dir.path().join("state").join(store::EVENTS))
                .unwrap()
                .len()
                <= 4096
        );
        h.shutdown();
        drop(h);

        let (modules, _sim) = build(&SimConfig::default());
        let h2 = Hwd::start(&config, modules, &NoKernelLog, t0).unwrap();
        assert!(h2.status().last_event_seq >= seq_before_restart);
    }

    mod consent {
        use super::*;
        use aituner_schema::RISK_TEXT_VERSION;

        type RealModules = (
            Vec<Box<dyn HwModule>>,
            Arc<Mutex<BTreeMap<KnobId, i32>>>,
            WriteLog,
        );

        fn real_modules() -> RealModules {
            let (hw, vals, writes) = FakeHw::new(
                "real-ryzen",
                true,
                vec![(ppt_spec(), 1000), (co_spec(C3), 0)],
            );
            (vec![Box::new(hw)], vals, writes)
        }

        #[test]
        fn no_consent_means_no_write() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            let (modules, _vals, writes) = real_modules();
            let mut h = Hwd::start(
                &cfg,
                modules,
                &BootIdLog(Some("boot-1".into())),
                Instant::now(),
            )
            .unwrap();

            assert!(h.status().monitor_only);
            assert!(exists(&dir, store::FACTORY));
            assert!(!exists(&dir, store::BOOT));
            assert!(!cfg.runtime_dir.join(store::BOOT).exists());
            assert!(writes.lock().unwrap().is_empty());

            h.set_goal(Goal::CoolPerformance).unwrap();
            assert_eq!(h.status().goal, Some(Goal::CoolPerformance));
            assert_eq!(
                state(&dir).read_json::<Goal>(store::GOAL),
                ReadOutcome::Ok(Goal::CoolPerformance)
            );
            assert!(writes.lock().unwrap().is_empty());

            assert_eq!(
                h.apply_candidate(&[ch(C3, -5)], Instant::now()),
                Err(ApiError::ConsentRequired)
            );
            assert!(writes.lock().unwrap().is_empty());
            assert!(!exists(&dir, store::BOOT));
        }

        #[test]
        fn resume_without_consent_writes_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            let saved_lkg = BTreeMap::from([(k("cpu.ppt_w"), 900), (k(C3), -10)]);
            state(&dir).write_json(store::LKG, &saved_lkg).unwrap();

            let (modules, vals, writes) = real_modules();
            let t0 = Instant::now();
            let mut h = Hwd::start(&cfg, modules, &BootIdLog(Some("boot-1".into())), t0).unwrap();
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());
            assert_eq!(vals.lock().unwrap()[&k("cpu.ppt_w")], 1000);
            assert_eq!(vals.lock().unwrap()[&k(C3)], 0);

            h.prepare_for_sleep();
            let outcome = h.resume_after_sleep(t0 + Duration::from_secs(5));
            assert_eq!(outcome, crate::core::ReapplyOutcome::Done);
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());
            assert!(!exists(&dir, store::BOOT));
            assert_eq!(file::<BTreeMap<KnobId, i32>>(&dir, store::LKG), saved_lkg);
        }

        #[test]
        fn factory_reset_works_without_consent() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            let saved_factory = FactoryFile {
                hardware_id: "real-ryzen".into(),
                values: BTreeMap::from([(k("cpu.ppt_w"), 1000), (k(C3), 0)]),
            };
            state(&dir)
                .write_json(store::FACTORY, &saved_factory)
                .unwrap();
            let saved_lkg = BTreeMap::from([(k("cpu.ppt_w"), 900), (k(C3), -10)]);
            state(&dir).write_json(store::LKG, &saved_lkg).unwrap();

            // Simulate BIOS lowering PPT to 800 and CO currently at -10 before daemon start.
            let (hw, vals, writes) = FakeHw::new(
                "real-ryzen",
                true,
                vec![(ppt_spec(), 800), (co_spec(C3), -10)],
            );
            let mut h = Hwd::start(
                &cfg,
                vec![Box::new(hw)],
                &BootIdLog(Some("boot-1".into())),
                Instant::now(),
            )
            .unwrap();
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());

            // Non-factory value must be refused even under FactoryReset intent.
            assert!(
                h.write_one(&k(C3), -5, crate::core::WriteIntent::FactoryReset)
                    .is_err()
            );
            assert!(writes.lock().unwrap().is_empty());

            h.factory_reset().unwrap();
            assert_eq!(vals.lock().unwrap()[&k("cpu.ppt_w")], 800);
            assert_eq!(vals.lock().unwrap()[&k(C3)], 0);
            let logged: BTreeMap<KnobId, i32> = writes.lock().unwrap().iter().cloned().collect();
            assert_eq!(logged[&k("cpu.ppt_w")], 800);
            assert_eq!(logged[&k(C3)], 0);
            assert!(h.status().stopped);
            assert!(h.status().monitor_only);
        }

        #[test]
        fn accept_risk_enables_writes() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            let saved_lkg = BTreeMap::from([(k("cpu.ppt_w"), 900), (k(C3), -10)]);
            state(&dir).write_json(store::LKG, &saved_lkg).unwrap();

            let (modules, vals, writes) = real_modules();
            let t0 = Instant::now();
            let mut h = Hwd::start(&cfg, modules, &BootIdLog(Some("boot-1".into())), t0).unwrap();
            h.set_goal(Goal::CoolPerformance).unwrap();
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());

            assert_eq!(
                h.accept_risk(RISK_TEXT_VERSION + 1, t0),
                Err(ApiError::ConsentRequired)
            );
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());

            let t1 = t0 + Duration::from_secs(1);
            assert_eq!(
                h.accept_risk(RISK_TEXT_VERSION, t1),
                Ok(crate::core::ReapplyOutcome::Done)
            );
            assert!(!h.status().monitor_only);
            assert!(exists(&dir, store::CONSENT));
            assert!(exists(&dir, store::BOOT));
            assert_eq!(vals.lock().unwrap()[&k("cpu.ppt_w")], 900);
            assert_eq!(vals.lock().unwrap()[&k(C3)], -10);

            h.apply_candidate(&[ch(C3, -15)], t1).unwrap();
            assert_eq!(vals.lock().unwrap()[&k(C3)], -15);
        }

        #[test]
        fn old_text_version_counts_as_no_consent() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            let old = store::ConsentFile {
                text_version: 0,
                accepted_at_unix_ms: 1_700_000_000_000,
            };
            state(&dir).write_json(store::CONSENT, &old).unwrap();

            let (modules, _vals, writes) = real_modules();
            let mut h = Hwd::start(
                &cfg,
                modules,
                &BootIdLog(Some("boot-1".into())),
                Instant::now(),
            )
            .unwrap();
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());
            assert_eq!(
                h.apply_candidate(&[ch(C3, -5)], Instant::now()),
                Err(ApiError::ConsentRequired)
            );
        }

        #[test]
        fn corrupt_consent_counts_as_no_consent() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            fs::create_dir_all(&cfg.state_dir).unwrap();
            fs::write(cfg.state_dir.join(store::CONSENT), "{corrupt").unwrap();

            let (modules, _vals, writes) = real_modules();
            let mut h = Hwd::start(
                &cfg,
                modules,
                &BootIdLog(Some("boot-1".into())),
                Instant::now(),
            )
            .unwrap();
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());
            assert_eq!(
                h.apply_candidate(&[ch(C3, -5)], Instant::now()),
                Err(ApiError::ConsentRequired)
            );
        }

        #[test]
        fn simulator_needs_no_consent() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            let (modules, sim) = build(&SimConfig::default());
            let mut h = Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).unwrap();
            assert!(!h.status().monitor_only);
            assert!(!exists(&dir, store::CONSENT));
            h.set_goal(Goal::CoolPerformance).unwrap();
            h.apply_candidate(&[ch(C3, -5)], Instant::now()).unwrap();
            assert_eq!(sim.value(&k(C3)), -5);
        }

        #[test]
        fn consent_does_not_hide_other_monitor_reasons() {
            let dir = tempfile::tempdir().unwrap();
            let cfg = real_cfg(&dir);
            let other_factory = FactoryFile {
                hardware_id: "other-hw".into(),
                values: BTreeMap::from([(k("cpu.ppt_w"), 1000), (k(C3), 0)]),
            };
            state(&dir)
                .write_json(store::FACTORY, &other_factory)
                .unwrap();

            let (modules, _vals, writes) = real_modules();
            let t0 = Instant::now();
            let mut h = Hwd::start(&cfg, modules, &BootIdLog(Some("boot-1".into())), t0).unwrap();
            assert!(h.status().monitor_only);
            assert_eq!(h.factory_reset(), Err(ApiError::MonitorOnly));
            assert_eq!(
                h.accept_risk(RISK_TEXT_VERSION, t0),
                Ok(crate::core::ReapplyOutcome::Done)
            );
            assert!(h.status().monitor_only);
            assert!(writes.lock().unwrap().is_empty());
            assert_eq!(
                h.apply_candidate(&[ch(C3, -5)], t0),
                Err(ApiError::MonitorOnly)
            );
        }
    }

    /// Tests of the final-review fixes: busy devices at start, saved values
    /// of knobs that are not offered, goal changes while a retry is pending,
    /// and boots without consent.
    mod aftercare {
        use super::*;
        use aituner_schema::{Direction, Unit};

        fn boost_spec() -> KnobSpec {
            KnobSpec {
                id: k("cpu.boost_limit_mhz"),
                unit: Unit::Mhz,
                step: 25,
                hw_min: 2000,
                hw_max: 6500,
                safe_min: 3000,
                safe_max: 6500,
                max_delta_per_change: 25,
                stable_direction: Direction::Decrease,
                min_margin_steps: 2,
                above_factory_requires_highest_performance: true,
                never_above_factory: false,
                factory_on_overheat: false,
                label: None,
                readback: true,
            }
        }

        const FAN: &str = "fan.test.pwm2_point1";

        fn fan_spec() -> KnobSpec {
            KnobSpec {
                id: k(FAN),
                unit: Unit::Pwm,
                step: 1,
                hw_min: 0,
                hw_max: 255,
                safe_min: 64,
                safe_max: 255,
                max_delta_per_change: 64,
                stable_direction: Direction::Increase,
                min_margin_steps: 13,
                above_factory_requires_highest_performance: false,
                never_above_factory: false,
                factory_on_overheat: true,
                label: None,
                readback: true,
            }
        }

        /// Not ready for the next `left` reads and writes (always, with
        /// `u32::MAX`), then it works; counts the reads.
        struct Busy {
            inner: FakeHw,
            left: Arc<AtomicU32>,
            reads: Arc<AtomicU32>,
            temp: Arc<Mutex<f64>>,
        }

        impl Busy {
            fn gate(&self) -> Result<(), HwError> {
                let left = self.left.load(Ordering::SeqCst);
                if left > 0 {
                    if left != u32::MAX {
                        self.left.store(left - 1, Ordering::SeqCst);
                    }
                    return Err(HwError::NotReady("busy".into()));
                }
                Ok(())
            }
        }

        impl HwModule for Busy {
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
                true
            }
            fn knobs(&self) -> Vec<KnobSpec> {
                self.inner.knobs()
            }
            fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.gate()?;
                self.inner.read_knob(id)
            }
            fn write_knob(&mut self, id: &KnobId, v: i32) -> Result<(), HwError> {
                self.gate()?;
                self.inner.write_knob(id, v)
            }
            fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
                Ok(vec![Sample {
                    metric: "t.temp_c".parse().unwrap(),
                    value: *self.temp.lock().unwrap(),
                }])
            }
            fn thermal_limits(&self) -> Vec<ThermalLimit> {
                vec![ThermalLimit {
                    metric: "t.temp_c".parse().unwrap(),
                    max_c: 97.0,
                }]
            }
        }

        struct Rig {
            module: Box<dyn HwModule>,
            left: Arc<AtomicU32>,
            reads: Arc<AtomicU32>,
            temp: Arc<Mutex<f64>>,
            vals: Arc<Mutex<BTreeMap<KnobId, i32>>>,
            writes: WriteLog,
        }

        fn busy(knobs: Vec<(KnobSpec, i32)>) -> Rig {
            busy_as("real-ryzen", knobs)
        }

        fn busy_as(name: &str, knobs: Vec<(KnobSpec, i32)>) -> Rig {
            let (hw, vals, writes) = FakeHw::new(name, true, knobs);
            let left = Arc::new(AtomicU32::new(0));
            let reads = Arc::new(AtomicU32::new(0));
            let temp = Arc::new(Mutex::new(50.0));
            Rig {
                module: Box::new(Busy {
                    inner: hw,
                    left: left.clone(),
                    reads: reads.clone(),
                    temp: temp.clone(),
                }),
                left,
                reads,
                temp,
                vals,
                writes,
            }
        }

        fn fast_cfg(dir: &TempDir) -> HwdConfig {
            HwdConfig {
                start_read_retries: 20,
                start_read_pause_ms: 0,
                ..real_cfg(dir)
            }
        }

        fn boot_id(n: u32) -> BootIdLog {
            BootIdLog(Some(format!("boot-{n}")))
        }

        fn co_and_fan() -> Vec<(KnobSpec, i32)> {
            vec![(co_spec(C3), 0), (fan_spec(), 150)]
        }

        /// Boot 1: core 3 kept at -10 (through -5), fan at factory.
        fn keep_co(dir: &TempDir) {
            write_consent(dir);
            let t0 = Instant::now();
            let rig = busy(co_and_fan());
            let mut h = Hwd::start(&fast_cfg(dir), vec![rig.module], &boot_id(1), t0).unwrap();
            h.set_goal(Goal::CoolPerformance).unwrap();
            for value in [-5, -10] {
                h.apply_candidate(&[ch(C3, value)], t0).unwrap();
                h.promote_candidate(t0).unwrap();
            }
            h.shutdown();
        }

        /// Boot 2: only the fan is offered; the fan is kept at 140.
        fn boot_without_co(dir: &TempDir) -> Hwd {
            let t0 = Instant::now();
            let rig = busy(vec![(fan_spec(), 150)]);
            Hwd::start(&fast_cfg(dir), vec![rig.module], &boot_id(2), t0).unwrap()
        }

        fn lkg_on_disk(dir: &TempDir) -> BTreeMap<KnobId, i32> {
            file(dir, store::LKG)
        }

        #[test]
        fn reads_that_are_busy_at_start_are_retried() {
            let dir = tempfile::tempdir().unwrap();
            keep_co(&dir);
            let rig = busy(co_and_fan());
            rig.left.store(7, Ordering::SeqCst);
            let h = Hwd::start(
                &fast_cfg(&dir),
                vec![rig.module],
                &boot_id(2),
                Instant::now(),
            )
            .expect("a few busy reads do not stop the start");
            assert_eq!(knob(&h, C3).lkg, -10);
            assert!(!h.status().monitor_only);
            assert_eq!(rig.vals.lock().unwrap()[&k(C3)], -10);
        }

        #[test]
        fn first_start_waits_for_a_busy_device_too() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let rig = busy(co_and_fan());
            rig.left.store(5, Ordering::SeqCst);
            let h = Hwd::start(
                &fast_cfg(&dir),
                vec![rig.module],
                &boot_id(1),
                Instant::now(),
            )
            .expect("start");
            assert_eq!(knob(&h, FAN).factory, 150);
        }

        #[test]
        fn reads_that_stay_busy_hide_the_knobs_for_this_run() {
            let dir = tempfile::tempdir().unwrap();
            keep_co(&dir);
            let rig = busy(co_and_fan());
            rig.left.store(u32::MAX, Ordering::SeqCst);
            let cfg = HwdConfig {
                start_read_retries: 3,
                ..fast_cfg(&dir)
            };
            let h = Hwd::start(&cfg, vec![rig.module], &boot_id(2), Instant::now())
                .expect("a device that never gets ready does not stop the start");
            // The first knob used up the wait: its first read and three
            // retries. The other knob gets a single try.
            assert_eq!(rig.reads.load(Ordering::SeqCst), 4 + 1);
            assert!(rig.writes.lock().unwrap().is_empty());
            assert!(h.knobs().is_empty());
            assert!(h.status().monitor_only);
            // The kept value is set aside and the factory entry stays.
            assert!(kinds(&h).contains(&EventKind::SavedValuesNotOffered { knobs: vec![k(C3)] }));
            assert_eq!(lkg_on_disk(&dir)[&k(C3)], -10);
            let factory: FactoryFile = file(&dir, store::FACTORY);
            assert_eq!(factory.values[&k(C3)], 0);
        }

        /// `knob` is in no boot file, and, with `factory`, in no factory file.
        fn assert_files_never_name(dir: &TempDir, knob: &str, factory: bool) {
            let mut paths = vec![
                state(dir).path(store::BOOT),
                dir.path().join("run").join(store::BOOT),
            ];
            if factory {
                paths.push(state(dir).path(store::FACTORY));
            }
            for path in paths {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                assert!(!text.contains(knob), "{}: {text}", path.display());
            }
        }

        #[test]
        fn a_first_capture_that_stays_busy_leaves_the_knob_out_of_every_file() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let t0 = Instant::now();
            let co = busy_as("real-co", vec![(co_spec(C3), 0), (co_spec(C4), 0)]);
            co.left.store(u32::MAX, Ordering::SeqCst);
            let fan = busy_as("real-fan", vec![(fan_spec(), 150)]);
            let cfg = HwdConfig {
                start_read_retries: 3,
                ..fast_cfg(&dir)
            };
            let h = Hwd::start(&cfg, vec![co.module, fan.module], &boot_id(1), t0)
                .expect("a busy device does not stop the first start");
            assert_eq!(co.reads.load(Ordering::SeqCst), 4 + 1);
            assert_eq!(
                h.knobs()
                    .iter()
                    .map(|s| s.spec.id.to_string())
                    .collect::<Vec<_>>(),
                [FAN]
            );
            assert!(!h.status().monitor_only);
            let factory: FactoryFile = file(&dir, store::FACTORY);
            assert_eq!(factory.values, BTreeMap::from([(k(FAN), 150)]));
            assert_files_never_name(&dir, "co.core", true);
        }

        #[test]
        fn a_knob_missing_from_the_factory_file_that_stays_busy_is_not_offered() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let t0 = Instant::now();
            // Boot 1: the CO module offers nothing yet.
            let co = busy_as("real-co", Vec::new());
            let fan = busy_as("real-fan", vec![(fan_spec(), 150)]);
            let mut h = Hwd::start(
                &fast_cfg(&dir),
                vec![co.module, fan.module],
                &boot_id(1),
                t0,
            )
            .unwrap();
            h.shutdown();
            drop(h);

            let co = busy_as("real-co", vec![(co_spec(C3), 0)]);
            co.left.store(u32::MAX, Ordering::SeqCst);
            let fan = busy_as("real-fan", vec![(fan_spec(), 150)]);
            let h = Hwd::start(
                &fast_cfg(&dir),
                vec![co.module, fan.module],
                &boot_id(2),
                t0,
            )
            .expect("a busy device does not stop the start");
            assert_eq!(h.knobs().len(), 1);
            assert!(!h.status().monitor_only);
            assert_files_never_name(&dir, "co.core", true);
        }

        #[test]
        fn a_busy_co_module_leaves_the_fans_offered_watched_and_the_tuned_value_safe() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let t0 = Instant::now();
            // Boot 1: core 3 kept at -10 (through -5), the fan at factory.
            let co = busy_as("real-co", vec![(co_spec(C3), 0), (co_spec(C4), 0)]);
            let fan = busy_as("real-fan", vec![(fan_spec(), 150)]);
            let mut h = Hwd::start(
                &fast_cfg(&dir),
                vec![co.module, fan.module],
                &boot_id(1),
                t0,
            )
            .unwrap();
            h.set_goal(Goal::CoolPerformance).unwrap();
            for value in [-5, -10] {
                h.apply_candidate(&[ch(C3, value)], t0).unwrap();
                h.promote_candidate(t0).unwrap();
            }
            h.shutdown();
            drop(h);

            // Boot 2: the CO device never answers a read.
            let co = busy_as("real-co", vec![(co_spec(C3), 0), (co_spec(C4), 0)]);
            co.left.store(u32::MAX, Ordering::SeqCst);
            let fan = busy_as("real-fan", vec![(fan_spec(), 150)]);
            let cfg = HwdConfig {
                start_read_retries: 3,
                ..fast_cfg(&dir)
            };
            let mut h = Hwd::start(&cfg, vec![co.module, fan.module], &boot_id(2), t0)
                .expect("a busy CO device does not stop the start");
            // One full wait for the first CO knob, one try for the second.
            assert_eq!(co.reads.load(Ordering::SeqCst), 4 + 1);
            assert_eq!(
                h.knobs()
                    .iter()
                    .map(|s| s.spec.id.to_string())
                    .collect::<Vec<_>>(),
                [FAN]
            );
            assert!(!h.status().monitor_only);
            assert!(kinds(&h).contains(&EventKind::SavedValuesNotOffered { knobs: vec![k(C3)] }));
            assert_files_never_name(&dir, "co.core4", false);

            // The fan is offered, watched and restored on a measured overheat.
            h.set_goal(Goal::CoolPerformance).unwrap();
            h.apply_candidate(&[ch(FAN, 120)], t0).unwrap();
            h.promote_candidate(t0).unwrap();
            assert_eq!(fan.vals.lock().unwrap()[&k(FAN)], 120);
            *fan.temp.lock().unwrap() = 98.0;
            h.tick(t0 + Duration::from_secs(1));
            assert_eq!(fan.vals.lock().unwrap()[&k(FAN)], 150);
            assert!(
                kinds(&h)
                    .iter()
                    .any(|e| matches!(e, EventKind::ThermalTrip { .. }))
            );
            *fan.temp.lock().unwrap() = 50.0;
            // The tuned value was saved along with the fan's.
            assert_eq!(lkg_on_disk(&dir)[&k(C3)], -10);
            h.shutdown();
            drop(h);

            // Boot 3: the device answers again and the value is back.
            let co = busy_as("real-co", vec![(co_spec(C3), 0), (co_spec(C4), 0)]);
            co.vals.lock().unwrap().insert(k(C3), 0);
            let fan = busy_as("real-fan", vec![(fan_spec(), 150)]);
            let h = Hwd::start(
                &fast_cfg(&dir),
                vec![co.module, fan.module],
                &boot_id(3),
                t0,
            )
            .unwrap();
            assert_eq!(knob(&h, C3).lkg, -10);
            assert_eq!(co.vals.lock().unwrap()[&k(C3)], -10);
        }

        #[test]
        fn saved_values_of_knobs_not_offered_survive_other_saves() {
            let dir = tempfile::tempdir().unwrap();
            keep_co(&dir);
            let t0 = Instant::now();
            let mut h = boot_without_co(&dir);
            assert!(kinds(&h).contains(&EventKind::SavedValuesNotOffered { knobs: vec![k(C3)] }));
            h.apply_candidate(&[ch(FAN, 140)], t0).unwrap();
            h.promote_candidate(t0).unwrap();
            assert_eq!(lkg_on_disk(&dir)[&k(C3)], -10);
            h.shutdown();
            drop(h);

            let rig = busy(co_and_fan());
            let h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(3), t0).unwrap();
            assert_eq!(knob(&h, C3).lkg, -10);
            assert_eq!(knob(&h, FAN).lkg, 140);
            assert_eq!(rig.vals.lock().unwrap()[&k(C3)], -10);
        }

        #[test]
        fn no_event_when_the_value_not_offered_is_factory() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let rig = busy(co_and_fan());
            let h = Hwd::start(
                &fast_cfg(&dir),
                vec![rig.module],
                &boot_id(1),
                Instant::now(),
            )
            .unwrap();
            drop(h);
            let h = boot_without_co(&dir);
            assert!(
                !kinds(&h)
                    .iter()
                    .any(|e| matches!(e, EventKind::SavedValuesNotOffered { .. }))
            );
        }

        #[test]
        fn factory_reset_names_the_knobs_it_could_not_reach_once() {
            let dir = tempfile::tempdir().unwrap();
            keep_co(&dir);
            let mut h = boot_without_co(&dir);
            let first = h.factory_reset();
            let Err(ApiError::Hardware { message, .. }) = first else {
                panic!("expected an error naming the knob: {first:?}");
            };
            assert!(message.contains(C3), "{message}");
            assert!(message.contains("restart"), "{message}");
            // Everything offered was reset all the same.
            assert_eq!(knob(&h, FAN).lkg, 150);
            // The set-aside value is dropped on purpose, so the next reset is clean.
            assert_eq!(h.factory_reset(), Ok(()));
            h.shutdown();
            drop(h);

            let rig = busy(co_and_fan());
            let h = Hwd::start(
                &fast_cfg(&dir),
                vec![rig.module],
                &boot_id(3),
                Instant::now(),
            )
            .unwrap();
            assert_eq!(knob(&h, C3).lkg, 0);
        }

        #[test]
        fn guard_acknowledgement_drops_the_values_set_aside() {
            let dir = tempfile::tempdir().unwrap();
            keep_co(&dir);
            let tripped = GuardFile {
                quick_crash_count: 2,
                tripped: true,
            };
            state(&dir).write_json(store::GUARD, &tripped).unwrap();
            let mut h = boot_without_co(&dir);
            assert!(h.status().guard_tripped);
            h.acknowledge_guard().unwrap();
            assert!(!lkg_on_disk(&dir).contains_key(&k(C3)) || lkg_on_disk(&dir)[&k(C3)] == 0);
            h.shutdown();
            drop(h);

            let rig = busy(co_and_fan());
            let h = Hwd::start(
                &fast_cfg(&dir),
                vec![rig.module],
                &boot_id(3),
                Instant::now(),
            )
            .unwrap();
            assert_eq!(knob(&h, C3).lkg, 0);
        }

        #[test]
        fn a_returning_value_meets_the_goals_ceiling_rule() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let t0 = Instant::now();
            let knobs = || vec![(boost_spec(), 5400), (fan_spec(), 150)];
            let rig = busy(knobs());
            let mut h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(1), t0).unwrap();
            h.set_goal(Goal::HighestPerformance).unwrap();
            h.apply_candidate(&[ch("cpu.boost_limit_mhz", 5425)], t0)
                .unwrap();
            h.promote_candidate(t0).unwrap();
            h.shutdown();
            drop(h);

            // The goal is no longer highest_performance when the knob is
            // missing ...
            let rig = busy(vec![(fan_spec(), 150)]);
            let mut h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(2), t0).unwrap();
            h.set_goal(Goal::CoolPerformance).unwrap();
            h.apply_candidate(&[ch(FAN, 140)], t0).unwrap();
            h.promote_candidate(t0).unwrap();
            assert_eq!(lkg_on_disk(&dir)[&k("cpu.boost_limit_mhz")], 5425);
            h.shutdown();
            drop(h);

            // ... so the value that returns is lowered at once.
            let rig = busy(knobs());
            let h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(3), t0).unwrap();
            assert_eq!(knob(&h, "cpu.boost_limit_mhz").lkg, 5400);
            assert!(
                kinds(&h)
                    .iter()
                    .any(|e| matches!(e, EventKind::LimitsSnappedToFactory { .. }))
            );
        }

        #[test]
        fn a_goal_change_while_a_retry_is_pending_only_lowers_and_saves() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let t0 = Instant::now();
            let rig = busy(vec![
                (boost_spec(), 5400),
                (co_spec(C3), 0),
                (co_spec(C4), 0),
            ]);
            let mut h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(1), t0).unwrap();
            h.set_goal(Goal::HighestPerformance).unwrap();
            h.apply_candidate(&[ch("cpu.boost_limit_mhz", 5425), ch(C3, -5)], t0)
                .unwrap();
            h.promote_candidate(t0).unwrap();
            h.prepare_for_sleep();
            rig.vals.lock().unwrap().insert(k(C3), 0);
            rig.left.store(u32::MAX, Ordering::SeqCst);
            assert_eq!(
                h.resume_after_sleep(t0),
                crate::core::ReapplyOutcome::RetryLater
            );
            assert!(h.reapply_pending());

            // The device recovers during the call: nothing is written or read.
            rig.left.store(6, Ordering::SeqCst);
            rig.writes.lock().unwrap().clear();
            let reads_before = rig.reads.load(Ordering::SeqCst);
            h.set_goal(Goal::CoolQuiet).unwrap();
            assert!(rig.writes.lock().unwrap().is_empty());
            assert_eq!(rig.reads.load(Ordering::SeqCst), reads_before);
            assert!(h.reapply_pending());
            assert!(!h.status().monitor_only);
            assert_eq!(knob(&h, "cpu.boost_limit_mhz").lkg, 5400);
            assert_eq!(knob(&h, C3).lkg, -5);
            let saved = lkg_on_disk(&dir);
            assert_eq!(saved[&k("cpu.boost_limit_mhz")], 5400);
            assert_eq!(saved[&k(C3)], -5);

            // The pending retry then writes the lowered values.
            rig.left.store(0, Ordering::SeqCst);
            assert_eq!(
                h.reapply(t0 + Duration::from_secs(1), false),
                crate::core::ReapplyOutcome::Done
            );
            let hw = rig.vals.lock().unwrap().clone();
            assert_eq!(hw[&k("cpu.boost_limit_mhz")], 5400);
            assert_eq!(hw[&k(C3)], -5);
            assert!(!h.status().monitor_only);
        }

        #[test]
        fn an_overheat_does_not_blame_a_kept_value_that_never_reached_the_hardware() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let t0 = Instant::now();
            let rig = busy(vec![(fan_spec(), 150)]);
            let mut h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(1), t0).unwrap();
            h.set_goal(Goal::CoolPerformance).unwrap();
            h.apply_candidate(&[ch(FAN, 120)], t0).unwrap();
            h.promote_candidate(t0).unwrap();
            h.shutdown();
            drop(h);

            // No consent now: the fan stays at the 150 the boot found.
            std::fs::remove_file(state(&dir).path(store::CONSENT)).unwrap();
            let rig = busy(vec![(fan_spec(), 150)]);
            let mut h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(2), t0).unwrap();
            assert_eq!(rig.vals.lock().unwrap()[&k(FAN)], 150);
            *rig.temp.lock().unwrap() = 98.0;
            h.tick(t0);
            // A measured overheat with the fan at factory blames nothing.
            if exists(&dir, store::FAILURES) {
                let failed: FailuresFile = file(&dir, store::FAILURES);
                assert!(
                    !failed.values.get(&k(FAN)).is_some_and(|v| v.contains(&120)),
                    "{failed:?}"
                );
            }
            assert!(h.failures.get(&k(FAN)).is_none_or(|v| !v.contains(&120)));
        }

        #[test]
        fn boots_without_consent_are_not_crashes_of_the_kept_values() {
            let dir = tempfile::tempdir().unwrap();
            write_consent(&dir);
            let t0 = Instant::now();
            let rig = busy(vec![(boost_spec(), 5400), (co_spec(C3), 0)]);
            let mut h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(1), t0).unwrap();
            h.set_goal(Goal::CoolPerformance).unwrap();
            h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
            h.promote_candidate(t0).unwrap();
            h.tick(t0 + Duration::from_secs(700));
            assert!(exists(&dir, store::LKG_STABLE));
            h.shutdown();
            drop(h);

            // A new risk text: the old consent no longer counts.
            state(&dir)
                .write_json(
                    store::CONSENT,
                    &store::ConsentFile {
                        text_version: 0,
                        accepted_at_unix_ms: 1,
                    },
                )
                .unwrap();
            let mut told = std::collections::BTreeSet::new();
            for n in 2..=5 {
                let rig = busy(vec![(boost_spec(), 5400), (co_spec(C3), 0)]);
                let h = Hwd::start(&fast_cfg(&dir), vec![rig.module], &boot_id(n), t0).unwrap();
                assert!(!h.status().guard_tripped, "boot {n}");
                assert!(rig.writes.lock().unwrap().is_empty(), "boot {n}");
                let events = kinds(&h);
                assert!(
                    !events.iter().any(|e| matches!(
                        e,
                        EventKind::UncleanBootAtLkg {
                            lkg_is_factory: false
                        } | EventKind::BootLoopGuardTripped
                    )),
                    "boot {n}: {events:?}"
                );
                // Dropped without a clean shutdown, like a crash.
                told.insert(h.status().unclean_start_id);
            }
            // The brain is told of each: the first one followed a shutdown.
            assert_eq!(told.len(), 4);
            let guard: GuardFile = file(&dir, store::GUARD);
            assert_eq!(guard.quick_crash_count, 0);
            assert!(!guard.tripped);
        }
    }
}
