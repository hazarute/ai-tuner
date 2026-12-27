//! Watchdogs that run inside hwd, independently of the tuning side:
//!
//! - **temperature**: while a candidate is active, or a cooling knob is off
//!   its factory value, every limited metric must be readable and within its
//!   limit;
//! - **heartbeat**: while a candidate is active, the tuning side must keep
//!   calling in;
//! - **LKG stability**: with no candidate active, an LKG applied at least
//!   the boot-loop window ago is marked stable.
//!
//! A candidate that fails a check is taken back to LKG. A measured overheat,
//! or a temperature that stays unreadable, also writes the cooling knobs back
//! to factory.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use aituner_schema::{CoolingEmergency, EventKind, MetricId, RevertReason};

use crate::core::Hwd;
use crate::store;

/// Unreadable ticks in a row before the cooling knobs are restored.
const UNREADABLE_TICKS: u32 = 3;

/// What the temperature check found.
enum Thermal {
    /// Every limited metric was read and is within its limit.
    Fine,
    /// A limited metric is above its limit.
    Trip {
        metric: MetricId,
        value_c: f64,
        limit_c: f64,
    },
    /// A limited metric could not be read: the module failed, left the
    /// metric out, or reported a value that is not a finite number.
    Unreadable(String),
}

impl Hwd {
    /// Records that the tuning side is alive at `now`.
    pub fn heartbeat(&mut self, now: Instant) {
        self.last_heartbeat = now;
    }

    /// Runs every watchdog once, at `now`:
    ///
    /// 1. With a candidate active, or a cooling knob off factory, checks
    ///    every limited temperature. A temperature above its limit is
    ///    recorded as `ThermalTrip`; either that or an unreadable temperature
    ///    takes the candidate back to LKG. The cooling knobs go back to
    ///    factory after a measured overheat at once, after an unreadable
    ///    temperature only when it lasts; see `watch_temperature`. A restore
    ///    that failed earlier is tried again, whatever the temperature.
    /// 2. With a candidate still active, takes it back to LKG if no
    ///    heartbeat came for longer than the heartbeat timeout.
    /// 3. With no candidate active, marks LKG stable once the boot-loop
    ///    window has passed since it was applied. Applying a candidate
    ///    clears that time; a revert that puts a non-factory LKG back on
    ///    restarts the window at the next tick, so only time LKG itself
    ///    spent on the hardware counts.
    ///
    /// At most one revert happens per call. A failed revert is printed and
    /// the remaining checks still run.
    pub fn tick(&mut self, now: Instant) {
        self.save_cooling_state();
        self.watch_temperature();

        let timeout = Duration::from_secs(self.cfg.heartbeat_timeout_s);
        if self.candidate.is_some() && now.saturating_duration_since(self.last_heartbeat) > timeout
        {
            self.log(EventKind::HeartbeatLost);
            self.revert_from_tick(RevertReason::HeartbeatLost);
        }

        // A revert that put LKG back on the hardware, here or since the last
        // tick, starts LKG's stability window now.
        if self.candidate.is_none() && self.lkg_restart_pending {
            self.lkg_restart_pending = false;
            self.lkg_applied_at = Some(now);
        }

        let window = Duration::from_secs(self.cfg.boot_loop_window_s);
        if self.candidate.is_none()
            && let Some(applied) = self.lkg_applied_at
            && now.saturating_duration_since(applied) >= window
        {
            // On failure the time is kept, so the next tick tries again.
            match self.store.touch(store::LKG_STABLE) {
                Ok(()) => self.lkg_applied_at = None,
                Err(e) => eprintln!("hwd: cannot write {}: {e}", store::LKG_STABLE),
            }
        }
    }

    /// The temperature part of [`Hwd::tick`].
    ///
    /// A measured overheat acts at once: it records the slow cooling values
    /// as failures, takes the candidate back and restores the cooling knobs.
    /// An unreadable temperature takes the candidate back at once too, but
    /// restores the cooling knobs only after [`UNREADABLE_TICKS`] in a row,
    /// none of them asleep or with a reapply pending: sensors may be missing
    /// around sleep and boot.
    fn watch_temperature(&mut self) {
        let checked = self.candidate.is_some() || !self.cooling_off_factory().is_empty();
        let mut too_hot = false;
        let mut emergency = None;
        let mut overheated = BTreeMap::new();
        match checked.then(|| self.check_thermal()) {
            None | Some(Thermal::Fine) => self.unreadable_ticks = 0,
            Some(Thermal::Trip {
                metric,
                value_c,
                limit_c,
            }) => {
                self.unreadable_ticks = 0;
                overheated = self.record_overheated_cooling();
                if self.candidate.is_some() || !self.trip_recorded {
                    self.trip_recorded = true;
                    self.log(EventKind::ThermalTrip {
                        metric,
                        value_c,
                        limit_c,
                        cooling: overheated.clone(),
                    });
                }
                too_hot = true;
                emergency = Some(CoolingEmergency::Overheat);
            }
            Some(Thermal::Unreadable(why)) => {
                eprintln!("hwd: temperature unreadable ({why}); treating it as too hot");
                self.unreadable_ticks = if self.sleeping || self.reapply_pending {
                    0
                } else {
                    self.unreadable_ticks.saturating_add(1)
                };
                too_hot = true;
                if self.unreadable_ticks >= UNREADABLE_TICKS {
                    emergency = Some(CoolingEmergency::TemperatureUnreadable);
                }
            }
        }
        if too_hot && self.candidate.is_some() {
            self.revert_from_tick(RevertReason::Thermal);
        }
        // A restore still owed for a measured overheat keeps that name, and
        // with it the right to write without consent.
        let emergency = match (emergency, self.cooling_owed) {
            (Some(CoolingEmergency::Overheat), _) | (_, Some(CoolingEmergency::Overheat)) => {
                Some(CoolingEmergency::Overheat)
            }
            (now, owed) => now.or(owed),
        };
        if let Some(emergency) = emergency {
            self.restore_cooling(emergency, &overheated);
        }
        // With nothing left to check, the next overheat is a new one.
        if !checked || self.cooling_off_factory().is_empty() {
            self.trip_recorded = false;
        }
    }

    /// Compares each module's raw telemetry with its thermal limits. A
    /// limit above which the value lies is reported in preference to an
    /// unreadable one, so the event names the measured value.
    fn check_thermal(&mut self) -> Thermal {
        let mut unreadable = None;
        for module in &mut self.modules {
            let limits = module.thermal_limits();
            if limits.is_empty() {
                continue;
            }
            let samples = match module.telemetry() {
                Ok(samples) => samples,
                Err(e) => {
                    unreadable.get_or_insert_with(|| format!("{}: {e}", module.name()));
                    continue;
                }
            };
            for limit in limits {
                let value = samples
                    .iter()
                    .find(|s| s.metric == limit.metric)
                    .map(|s| s.value);
                match value {
                    Some(v) if !v.is_finite() => {
                        unreadable.get_or_insert_with(|| format!("{} is {v}", limit.metric));
                    }
                    Some(v) if v > limit.max_c => {
                        return Thermal::Trip {
                            metric: limit.metric,
                            value_c: v,
                            limit_c: limit.max_c,
                        };
                    }
                    Some(_) => {}
                    None => {
                        unreadable.get_or_insert_with(|| format!("{} is missing", limit.metric));
                    }
                }
            }
        }
        unreadable.map_or(Thermal::Fine, Thermal::Unreadable)
    }

    /// Takes the candidate back to LKG for `reason`, printing any failure.
    fn revert_from_tick(&mut self, reason: RevertReason) {
        if let Err(e) = self.revert_to_lkg(reason) {
            eprintln!("hwd: taking the candidate back failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use aituner_hw_api::{HwError, HwModule};
    use aituner_hw_sim::{SimConfig, SimHandle, build};
    use aituner_schema::{
        ApiError, CoolingEmergency, Direction, EventKind, Goal, KnobChange, KnobId, KnobSpec,
        MetricId, Rejection, RevertReason, Sample, ThermalLimit, Unit,
    };
    use tempfile::TempDir;

    use crate::config::HwdConfig;
    use crate::core::{Hwd, MonitorReason};
    use crate::store::{self, Store};

    const C3: &str = "cpu.co.core3";

    fn k(s: &str) -> KnobId {
        s.parse().unwrap()
    }

    fn ch(knob: &str, value: i32) -> KnobChange {
        KnobChange {
            knob: k(knob),
            value,
        }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn hwd_on(modules: Vec<Box<dyn HwModule>>) -> (Hwd, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = HwdConfig {
            socket_path: dir.path().join("hwd.sock"),
            state_dir: dir.path().join("state"),
            ..HwdConfig::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        let mut h = Hwd::for_test(modules, store, cfg);
        h.set_goal(Goal::CoolPerformance).unwrap();
        (h, dir)
    }

    fn ready() -> (Hwd, SimHandle, TempDir) {
        let (modules, sim) = build(&SimConfig::default());
        let (h, dir) = hwd_on(modules);
        (h, sim, dir)
    }

    fn new_kinds(h: &Hwd, seq: u64) -> Vec<EventKind> {
        h.events_since(seq).into_iter().map(|e| e.kind).collect()
    }

    fn seq(h: &Hwd) -> u64 {
        h.status().last_event_seq
    }

    fn state(dir: &TempDir) -> PathBuf {
        dir.path().join("state")
    }

    fn stable_marker(dir: &TempDir) -> bool {
        state(dir).join(store::LKG_STABLE).exists()
    }

    fn lkg_of(h: &Hwd, knob: &str) -> i32 {
        h.knobs()
            .into_iter()
            .find(|s| s.spec.id == k(knob))
            .map(|s| s.lkg)
            .unwrap_or_else(|| panic!("no knob {knob}"))
    }

    fn thermal_revert() -> EventKind {
        EventKind::CandidateReverted {
            reason: RevertReason::Thermal,
        }
    }

    #[test]
    fn thermal_trip_reverts_candidate() {
        let (mut h, sim, _dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.apply_candidate(&[ch(C3, -10)], t0).unwrap();
        let s = seq(&h);
        sim.set_metric("cpu.temp_c", 96.0);
        h.tick(t0 + secs(1));
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(
            new_kinds(&h, s),
            vec![
                EventKind::ThermalTrip {
                    metric: "cpu.temp_c".parse().unwrap(),
                    value_c: 96.0,
                    limit_c: 95.0,
                    cooling: BTreeMap::new(),
                },
                thermal_revert(),
            ]
        );
    }

    #[test]
    fn temperature_at_limit_keeps_candidate() {
        let (mut h, sim, _dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        let s = seq(&h);
        sim.set_metric("cpu.temp_c", 95.0);
        sim.set_metric("gpu.temp_c", 87.0);
        h.tick(t0 + secs(1));
        assert!(h.status().candidate_active);
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn thermal_without_candidate_is_silent() {
        let (mut h, sim, _dir) = ready();
        let s = seq(&h);
        sim.set_metric("cpu.temp_c", 99.0);
        h.tick(Instant::now());
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn telemetry_failure_without_candidate_is_silent() {
        let (mut h, sim, _dir) = ready();
        let s = seq(&h);
        sim.set_fail_telemetry(true);
        h.tick(Instant::now());
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn telemetry_failure_reverts_candidate() {
        let (mut h, sim, _dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.apply_candidate(&[ch(C3, -10)], t0).unwrap();
        let s = seq(&h);
        sim.set_fail_telemetry(true);
        h.tick(t0 + secs(1));
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(new_kinds(&h, s), vec![thermal_revert()]);
    }

    /// How [`Tampered`] spoils one metric of the wrapped module.
    #[derive(Clone, Copy)]
    enum Spoil {
        /// The metric is left out of the telemetry.
        Drop,
        /// The metric reports this value, which may be non-finite.
        Value(f64),
    }

    /// Wraps a simulated module and spoils one metric of its telemetry,
    /// which the simulator cannot do.
    struct Tampered {
        inner: Box<dyn HwModule>,
        metric: MetricId,
        spoil: Spoil,
    }

    impl HwModule for Tampered {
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
            self.inner.write_knob(id, value)
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            let samples = self.inner.telemetry()?;
            Ok(samples
                .into_iter()
                .filter_map(|mut s| {
                    if s.metric != self.metric {
                        return Some(s);
                    }
                    match self.spoil {
                        Spoil::Drop => None,
                        Spoil::Value(v) => {
                            s.value = v;
                            Some(s)
                        }
                    }
                })
                .collect())
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            self.inner.thermal_limits()
        }
    }

    /// A candidate on modules whose `gpu.temp_c` is spoiled as `spoil`.
    /// Returns the daemon, the simulator and the event sequence after the
    /// candidate was applied at `t0`.
    fn spoiled(spoil: Spoil, t0: Instant) -> (Hwd, SimHandle, TempDir, u64) {
        let (modules, sim) = build(&SimConfig::default());
        let modules = modules
            .into_iter()
            .map(|inner| {
                Box::new(Tampered {
                    inner,
                    metric: "gpu.temp_c".parse().unwrap(),
                    spoil,
                }) as Box<dyn HwModule>
            })
            .collect();
        let (mut h, dir) = hwd_on(modules);
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        let s = seq(&h);
        (h, sim, dir, s)
    }

    #[test]
    fn missing_limited_metric_reverts_candidate() {
        let t0 = Instant::now();
        let (mut h, sim, _dir, s) = spoiled(Spoil::Drop, t0);
        h.tick(t0 + secs(1));
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(new_kinds(&h, s), vec![thermal_revert()]);
    }

    #[test]
    fn non_finite_limited_metric_reverts_candidate() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let t0 = Instant::now();
            let (mut h, sim, _dir, s) = spoiled(Spoil::Value(value), t0);
            h.tick(t0 + secs(1));
            assert!(!h.status().candidate_active, "{value}");
            assert_eq!(sim.value(&k(C3)), 0, "{value}");
            assert_eq!(new_kinds(&h, s), vec![thermal_revert()], "{value}");
        }
    }

    #[test]
    fn spoiled_metric_without_candidate_is_silent() {
        let t0 = Instant::now();
        let (mut h, _sim, _dir, _) = spoiled(Spoil::Drop, t0);
        h.revert_to_lkg(RevertReason::Requested).unwrap();
        let s = seq(&h);
        h.tick(t0 + secs(1));
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn heartbeat_records_time() {
        let (mut h, _sim, _dir) = ready();
        let t = Instant::now() + secs(42);
        h.heartbeat(t);
        assert_eq!(h.last_heartbeat(), t);
    }

    #[test]
    fn heartbeat_keeps_candidate() {
        let (mut h, sim, _dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        let s = seq(&h);
        h.heartbeat(t0 + secs(60));
        h.tick(t0 + secs(149));
        assert!(h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), -5);
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn heartbeat_loss_reverts_candidate() {
        let (mut h, sim, _dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        let s = seq(&h);
        h.heartbeat(t0 + secs(60));
        h.tick(t0 + secs(151));
        assert!(!h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(
            new_kinds(&h, s),
            vec![
                EventKind::HeartbeatLost,
                EventKind::CandidateReverted {
                    reason: RevertReason::HeartbeatLost
                },
            ]
        );
    }

    #[test]
    fn thermal_revert_skips_heartbeat_check() {
        let (mut h, sim, _dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        let s = seq(&h);
        sim.set_metric("cpu.temp_c", 96.0);
        h.tick(t0 + secs(500));
        let new = new_kinds(&h, s);
        assert_eq!(new.len(), 2, "{new:?}");
        assert!(matches!(new[0], EventKind::ThermalTrip { .. }), "{new:?}");
        assert_eq!(new[1], thermal_revert());
    }

    #[test]
    fn failed_revert_in_tick_does_not_stop_it() {
        let (mut h, sim, _dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        sim.set_fail_writes(true);
        h.tick(t0 + secs(200));
        assert!(!h.status().candidate_active);
        assert!(h.status().monitor_only);
        let new = new_kinds(&h, 0);
        assert!(new.contains(&EventKind::HeartbeatLost), "{new:?}");
        assert!(
            new.contains(&EventKind::CandidateReverted {
                reason: RevertReason::HeartbeatLost
            }),
            "{new:?}"
        );
    }

    #[test]
    fn lkg_stable_marker_after_window() {
        let (mut h, _sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        h.tick(t0 + secs(599));
        assert!(!stable_marker(&dir));
        assert_eq!(h.lkg_applied_at(), Some(t0));
        h.tick(t0 + secs(600));
        assert!(stable_marker(&dir));
        assert_eq!(h.lkg_applied_at(), None);
    }

    #[test]
    fn lkg_equal_to_factory_gets_no_stable_marker() {
        let (mut h, _sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.apply_candidate(&[ch(C3, 0)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        assert_eq!(h.lkg_applied_at(), None);
        h.tick(t0 + secs(600));
        assert!(!stable_marker(&dir));
    }

    #[test]
    fn promote_restarts_stability_window() {
        let (mut h, _sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        h.tick(t0 + secs(600));
        assert!(stable_marker(&dir));

        let t1 = t0 + secs(700);
        h.apply_candidate(&[ch(C3, -10)], t1).unwrap();
        h.promote_candidate(t1).unwrap();
        assert!(!stable_marker(&dir));
        assert_eq!(h.lkg_applied_at(), Some(t1));
        h.tick(t1 + secs(599));
        assert!(!stable_marker(&dir));
        h.tick(t1 + secs(600));
        assert!(stable_marker(&dir));
    }

    #[test]
    fn promote_fails_if_stable_marker_cannot_be_removed() {
        let (mut h, sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        // A non-empty directory in place of the marker cannot be removed.
        let marker = state(&dir).join(store::LKG_STABLE);
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("x"), "").unwrap();
        let s = seq(&h);
        let result = h.promote_candidate(t0);
        let Err(ApiError::Hardware { message, .. }) = result else {
            panic!("expected a hardware error, got {result:?}");
        };
        assert!(message.contains(store::LKG_STABLE), "{message}");
        // Nothing was promoted: the candidate stays under test.
        assert!(h.status().candidate_active);
        assert_eq!(sim.value(&k(C3)), -5);
        assert_eq!(lkg_of(&h, C3), 0);
        assert!(!state(&dir).join(store::LKG).exists());
        assert_eq!(h.lkg_applied_at(), None);
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn promote_removes_stable_marker_before_saving_lkg() {
        let (mut h, _sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        h.tick(t0 + secs(600));
        assert!(stable_marker(&dir));

        // Saving the new LKG fails; the old LKG's marker must already be gone.
        h.apply_candidate(&[ch(C3, -10)], t0 + secs(700)).unwrap();
        fs::create_dir(state(&dir).join("lkg.json.tmp")).unwrap();
        let result = h.promote_candidate(t0 + secs(700));
        assert!(
            matches!(result, Err(ApiError::Hardware { .. })),
            "{result:?}"
        );
        assert!(!stable_marker(&dir));
        assert!(h.status().candidate_active);
        assert_eq!(lkg_of(&h, C3), -5);
        let file: BTreeMap<KnobId, i32> =
            match Store::open(&state(&dir)).unwrap().read_json(store::LKG) {
                store::ReadOutcome::Ok(v) => v,
                other => panic!("lkg.json not readable: {other:?}"),
            };
        assert_eq!(file[&k(C3)], -5);
    }

    #[test]
    fn no_stable_marker_after_total_revert_failure() {
        let (mut h, sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        h.apply_candidate(&[ch(C3, -10)], t0).unwrap();
        sim.set_fail_writes(true);
        assert!(h.revert_to_lkg(RevertReason::Requested).is_err());
        assert!(h.status().monitor_only);
        assert_eq!(h.lkg_applied_at(), None);
        h.tick(t0 + secs(600));
        assert!(!stable_marker(&dir));
    }

    #[test]
    fn no_stable_marker_while_candidate_active() {
        let (mut h, _sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        // Candidate time never counts toward the LKG window.
        h.apply_candidate(&[ch(C3, -10)], t0 + secs(1)).unwrap();
        assert_eq!(h.lkg_applied_at(), None);
        h.heartbeat(t0 + secs(590));
        h.tick(t0 + secs(600));
        assert!(h.status().candidate_active);
        assert!(!stable_marker(&dir));

        // LKG is back on the hardware: the window starts at the next tick.
        h.revert_to_lkg(RevertReason::Requested).unwrap();
        let t1 = t0 + secs(601);
        h.tick(t1);
        assert_eq!(h.lkg_applied_at(), Some(t1));
        assert!(!stable_marker(&dir));
        h.tick(t1 + secs(599));
        assert!(!stable_marker(&dir));
        h.tick(t1 + secs(600));
        assert!(stable_marker(&dir));
        assert_eq!(h.lkg_applied_at(), None);
    }

    #[test]
    fn revert_in_tick_restarts_window_at_that_tick() {
        let (mut h, _sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        h.apply_candidate(&[ch(C3, -10)], t0).unwrap();
        // The heartbeat is lost at t0+700; LKG goes back on at that tick.
        let t1 = t0 + secs(700);
        h.tick(t1);
        assert!(!h.status().candidate_active);
        assert_eq!(h.lkg_applied_at(), Some(t1));
        assert!(!stable_marker(&dir));
        h.tick(t1 + secs(599));
        assert!(!stable_marker(&dir));
        h.tick(t1 + secs(600));
        assert!(stable_marker(&dir));
    }

    #[test]
    fn revert_to_factory_lkg_does_not_restart_window() {
        let (mut h, _sim, dir) = ready();
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.apply_candidate(&[ch(C3, 0)], t0).unwrap();
        h.revert_to_lkg(RevertReason::Requested).unwrap();
        h.tick(t0 + secs(1));
        assert_eq!(h.lkg_applied_at(), None);
        h.tick(t0 + secs(1000));
        assert!(!stable_marker(&dir));
    }

    /// Wraps a simulated module so that writing one value to one knob
    /// fails, which the simulator cannot do per value.
    struct FailOneWrite {
        inner: Box<dyn HwModule>,
        knob: KnobId,
        value: i32,
        armed: Arc<AtomicBool>,
    }

    impl HwModule for FailOneWrite {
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
            if self.armed.load(Ordering::SeqCst) && *id == self.knob && value == self.value {
                return Err(HwError::Device("rigged write failure".into()));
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
    fn factory_fallback_does_not_restart_window() {
        let (modules, sim) = build(&SimConfig::default());
        let armed = Arc::new(AtomicBool::new(false));
        let modules = modules
            .into_iter()
            .map(|inner| {
                Box::new(FailOneWrite {
                    inner,
                    knob: k(C3),
                    value: -5,
                    armed: armed.clone(),
                }) as Box<dyn HwModule>
            })
            .collect();
        let (mut h, dir) = hwd_on(modules);
        let t0 = Instant::now();
        h.apply_candidate(&[ch(C3, -5)], t0).unwrap();
        h.promote_candidate(t0).unwrap();
        h.apply_candidate(&[ch(C3, -10)], t0).unwrap();
        // Restoring LKG (-5) fails, so factory goes on and becomes LKG.
        armed.store(true, Ordering::SeqCst);
        assert!(h.revert_to_lkg(RevertReason::Requested).is_err());
        assert!(!h.status().monitor_only);
        assert_eq!(sim.value(&k(C3)), 0);
        assert_eq!(lkg_of(&h, C3), 0);
        h.tick(t0 + secs(1));
        assert_eq!(h.lkg_applied_at(), None);
        h.tick(t0 + secs(1000));
        assert!(!stable_marker(&dir));
    }

    const FAN1: &str = "fan.test.pwm2_point1";
    const FAN2: &str = "fan.test.pwm2_point2";
    const FAN_FACTORY: i32 = 150;

    /// What a [`Cooled`] module holds and how it misbehaves.
    #[derive(Default)]
    struct Rack {
        values: BTreeMap<KnobId, i32>,
        temp_c: f64,
        unreadable: bool,
        /// Writes to these knobs fail.
        refused: Vec<KnobId>,
        /// How often the telemetry was read.
        reads: u32,
        writes: Vec<(KnobId, i32)>,
    }

    /// Two cooling knobs behind one temperature sensor limited to 97 degrees.
    struct Cooled(Arc<Mutex<Rack>>);

    impl HwModule for Cooled {
        fn name(&self) -> &str {
            "cooled"
        }
        fn hardware_id(&self) -> String {
            "cooled".into()
        }
        fn real_hardware(&self) -> bool {
            false
        }
        fn writable(&self) -> bool {
            true
        }
        fn knobs(&self) -> Vec<KnobSpec> {
            [FAN1, FAN2]
                .map(|id| KnobSpec {
                    id: k(id),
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
                })
                .to_vec()
        }
        fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
            let rack = self.0.lock().unwrap();
            rack.values
                .get(id)
                .copied()
                .ok_or_else(|| HwError::UnknownKnob(id.clone()))
        }
        fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
            let mut rack = self.0.lock().unwrap();
            if rack.refused.contains(id) {
                return Err(HwError::Device("refused".into()));
            }
            rack.writes.push((id.clone(), value));
            rack.values.insert(id.clone(), value);
            Ok(())
        }
        fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
            let mut rack = self.0.lock().unwrap();
            rack.reads += 1;
            if rack.unreadable {
                return Err(HwError::Device("no sensor".into()));
            }
            Ok(vec![Sample {
                metric: fan_metric(),
                value: rack.temp_c,
            }])
        }
        fn thermal_limits(&self) -> Vec<ThermalLimit> {
            vec![ThermalLimit {
                metric: fan_metric(),
                max_c: 97.0,
            }]
        }
    }

    fn fan_metric() -> MetricId {
        "fan.test.temp_c".parse().unwrap()
    }

    type Shared = Arc<Mutex<Rack>>;

    /// An hwd whose two cooling knobs are at factory.
    fn cooled() -> (Hwd, Shared, TempDir) {
        let rack = Arc::new(Mutex::new(Rack {
            values: BTreeMap::from([(k(FAN1), FAN_FACTORY), (k(FAN2), FAN_FACTORY)]),
            temp_c: 50.0,
            ..Rack::default()
        }));
        let (h, dir) = hwd_on(vec![Box::new(Cooled(rack.clone()))]);
        (h, rack, dir)
    }

    /// An hwd that keeps each knob in `knobs` at 120, below factory.
    fn slowed(knobs: &[&str]) -> (Hwd, Shared, TempDir) {
        let (mut h, rack, dir) = cooled();
        let now = Instant::now();
        let changes: Vec<KnobChange> = knobs.iter().map(|knob| ch(knob, 120)).collect();
        h.apply_candidate(&changes, now).unwrap();
        h.promote_candidate(now).unwrap();
        rack.lock().unwrap().writes.clear();
        (h, rack, dir)
    }

    fn hw(rack: &Shared, knob: &str) -> i32 {
        rack.lock().unwrap().values[&k(knob)]
    }

    fn saved_lkg(dir: &TempDir, knob: &str) -> i32 {
        let bytes = fs::read(state(dir).join(store::LKG)).unwrap();
        let lkg: BTreeMap<KnobId, i32> = serde_json::from_slice(&bytes).unwrap();
        lkg[&k(knob)]
    }

    /// A trip that found `cooling` below factory.
    fn overheat(cooling: &[(&str, &[i32])]) -> EventKind {
        EventKind::ThermalTrip {
            metric: fan_metric(),
            value_c: 98.0,
            limit_c: 97.0,
            cooling: cooling
                .iter()
                .map(|(knob, values)| (k(knob), values.to_vec()))
                .collect(),
        }
    }

    fn cooling_restored(knobs: &[&str]) -> EventKind {
        restored(knobs, CoolingEmergency::Overheat)
    }

    fn restored(knobs: &[&str], emergency: CoolingEmergency) -> EventKind {
        EventKind::CoolingRestored {
            knobs: knobs.iter().map(|knob| k(knob)).collect(),
            emergency,
            without_consent: false,
        }
    }

    fn set_temp(rack: &Shared, temp_c: f64) {
        rack.lock().unwrap().temp_c = temp_c;
    }

    fn set_unreadable(rack: &Shared, unreadable: bool) {
        rack.lock().unwrap().unreadable = unreadable;
    }

    /// Runs `count` watchdog ticks, one second apart from `start` on.
    fn ticks(h: &mut Hwd, start: Instant, count: u64) {
        for n in 0..count {
            h.tick(start + secs(n));
        }
    }

    fn trips(h: &Hwd, since: u64) -> usize {
        new_kinds(h, since)
            .iter()
            .filter(|e| matches!(e, EventKind::ThermalTrip { .. }))
            .count()
    }

    #[test]
    fn overheat_without_candidate_restores_cooling_to_factory() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        let s = seq(&h);
        rack.lock().unwrap().temp_c = 98.0;
        let now = Instant::now();
        h.tick(now);
        assert_eq!(
            new_kinds(&h, s),
            vec![overheat(&[(FAN1, &[120])]), cooling_restored(&[FAN1])]
        );
        assert_eq!(lkg_of(&h, FAN1), FAN_FACTORY);
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
        // Only the knob that was off factory is written.
        assert_eq!(rack.lock().unwrap().writes, vec![(k(FAN1), FAN_FACTORY)]);
        // Nothing is left to protect, although it is still hot.
        let s = seq(&h);
        h.tick(now + secs(1));
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn overheat_with_candidate_reverts_then_restores_cooling() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        let now = Instant::now();
        h.apply_candidate(&[ch(FAN1, 100)], now).unwrap();
        let s = seq(&h);
        rack.lock().unwrap().writes.clear();
        rack.lock().unwrap().temp_c = 98.0;
        h.tick(now + secs(1));
        assert_eq!(
            new_kinds(&h, s),
            vec![
                overheat(&[(FAN1, &[100, 120])]),
                thermal_revert(),
                cooling_restored(&[FAN1])
            ]
        );
        // The revert does not put the kept 120 back: it is a failure point
        // by now, so factory goes in its place and is written once.
        assert_eq!(
            rack.lock().unwrap().writes,
            vec![(k(FAN1), FAN_FACTORY), (k(FAN2), FAN_FACTORY)]
        );
        assert_eq!(lkg_of(&h, FAN1), FAN_FACTORY);
    }

    #[test]
    fn unreadable_temperature_restores_cooling() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        let s = seq(&h);
        set_unreadable(&rack, true);
        let now = Instant::now();
        ticks(&mut h, now, 2);
        assert!(new_kinds(&h, s).is_empty());
        assert_eq!(hw(&rack, FAN1), 120);
        h.tick(now + secs(2));
        assert_eq!(
            new_kinds(&h, s),
            vec![restored(&[FAN1], CoolingEmergency::TemperatureUnreadable)]
        );
        assert_eq!(lkg_of(&h, FAN1), FAN_FACTORY);
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
    }

    #[test]
    fn no_thermal_read_when_cooling_at_factory_and_no_candidate() {
        let (mut h, rack, _dir) = cooled();
        let s = seq(&h);
        rack.lock().unwrap().temp_c = 98.0;
        h.tick(Instant::now());
        assert_eq!(rack.lock().unwrap().reads, 0);
        assert!(new_kinds(&h, s).is_empty());
    }

    #[test]
    fn cooling_restore_persists_lkg() {
        let (mut h, rack, dir) = slowed(&[FAN1]);
        assert_eq!(saved_lkg(&dir, FAN1), 120);
        rack.lock().unwrap().temp_c = 98.0;
        h.tick(Instant::now());
        assert_eq!(saved_lkg(&dir, FAN1), FAN_FACTORY);
    }

    #[test]
    fn hardware_off_factory_alone_keeps_the_cooling_check_on() {
        let (mut h, rack, _dir) = cooled();
        h.on_hardware.insert(k(FAN1), 120);
        rack.lock().unwrap().values.insert(k(FAN1), 120);
        rack.lock().unwrap().temp_c = 98.0;
        h.tick(Instant::now());
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
    }

    #[test]
    fn failed_cooling_restore_keeps_lkg_and_is_retried() {
        let (mut h, rack, dir) = slowed(&[FAN1, FAN2]);
        let now = Instant::now();
        let s = seq(&h);
        {
            let mut rack = rack.lock().unwrap();
            rack.refused = vec![k(FAN1)];
            rack.temp_c = 98.0;
        }
        h.tick(now);
        let new = new_kinds(&h, s);
        assert_eq!(
            new[..2],
            [
                overheat(&[(FAN1, &[120]), (FAN2, &[120])]),
                cooling_restored(&[FAN2])
            ],
            "{new:?}"
        );
        assert!(
            matches!(new[2..], [EventKind::RevertFailed { .. }]),
            "{new:?}"
        );
        assert_eq!((hw(&rack, FAN1), hw(&rack, FAN2)), (120, FAN_FACTORY));
        assert_eq!(lkg_of(&h, FAN1), 120);
        assert_eq!(saved_lkg(&dir, FAN1), 120);
        assert_eq!(saved_lkg(&dir, FAN2), FAN_FACTORY);
        assert!(matches!(
            h.apply_candidate(&[ch(FAN2, 140)], now),
            Err(ApiError::Hardware { .. })
        ));

        // The restore is owed even once the temperature is fine again, and
        // the same failure is not recorded a second time.
        rack.lock().unwrap().temp_c = 50.0;
        let s = seq(&h);
        h.tick(now + secs(1));
        assert!(
            !new_kinds(&h, s)
                .iter()
                .any(|e| matches!(e, EventKind::RevertFailed { .. })),
        );
        assert_eq!(hw(&rack, FAN1), 120);

        rack.lock().unwrap().refused.clear();
        let s = seq(&h);
        h.tick(now + secs(2));
        assert_eq!(new_kinds(&h, s), vec![cooling_restored(&[FAN1])]);
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
        assert_eq!(saved_lkg(&dir, FAN1), FAN_FACTORY);
        h.apply_candidate(&[ch(FAN2, 140)], now + secs(3)).unwrap();
    }

    #[test]
    fn unsaved_cooling_lkg_is_saved_on_a_later_tick() {
        let (mut h, rack, dir) = slowed(&[FAN1]);
        let path = state(&dir).join(store::LKG);
        fs::remove_file(&path).unwrap();
        fs::create_dir_all(path.join("in_the_way")).unwrap();
        rack.lock().unwrap().temp_c = 98.0;
        let now = Instant::now();
        h.tick(now);
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
        fs::remove_dir_all(&path).unwrap();
        rack.lock().unwrap().temp_c = 50.0;
        h.tick(now + secs(1));
        assert_eq!(saved_lkg(&dir, FAN1), FAN_FACTORY);
    }

    #[test]
    fn cooling_is_restored_after_a_failed_revert_only() {
        for (reason, expected) in [
            (MonitorReason::RevertFailed, FAN_FACTORY),
            (MonitorReason::HardwareChanged, 120),
        ] {
            for without_consent in [false, true] {
                let (mut h, rack, _dir) = slowed(&[FAN1]);
                h.monitor = Some(reason);
                h.consent_required = without_consent;
                set_temp(&rack, 98.0);
                h.tick(Instant::now());
                assert_eq!(hw(&rack, FAN1), expected, "{reason:?} {without_consent}");
            }
        }
    }

    #[test]
    fn overheat_records_the_cooling_restore_that_the_revert_did() {
        let (mut h, rack, _dir) = cooled();
        let now = Instant::now();
        h.apply_candidate(&[ch(FAN1, 100)], now).unwrap();
        let s = seq(&h);
        set_temp(&rack, 98.0);
        h.tick(now + secs(1));
        assert_eq!(
            new_kinds(&h, s),
            vec![
                overheat(&[(FAN1, &[100])]),
                thermal_revert(),
                cooling_restored(&[FAN1])
            ]
        );
    }

    #[test]
    fn cooling_stuck_overheat_is_recorded_once_without_a_candidate() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        rack.lock().unwrap().refused = vec![k(FAN1)];
        set_temp(&rack, 98.0);
        let s = seq(&h);
        ticks(&mut h, Instant::now(), 2);
        assert_eq!(trips(&h, s), 1, "{:?}", new_kinds(&h, s));
    }

    #[test]
    fn overheat_is_recorded_again_in_a_later_episode() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        let now = Instant::now();
        rack.lock().unwrap().refused = vec![k(FAN1)];
        set_temp(&rack, 98.0);
        ticks(&mut h, now, 2);
        rack.lock().unwrap().refused.clear();
        h.tick(now + secs(2));
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);

        // A candidate that overheats is recorded and reverted as thermal.
        set_temp(&rack, 50.0);
        h.apply_candidate(&[ch(FAN1, 140)], now).unwrap();
        let s = seq(&h);
        set_temp(&rack, 98.0);
        h.tick(now + secs(3));
        assert_eq!(trips(&h, s), 1);
        assert!(new_kinds(&h, s).contains(&thermal_revert()));

        // So is a later overheat with no candidate.
        set_temp(&rack, 50.0);
        h.apply_candidate(&[ch(FAN1, 134)], now).unwrap_err();
        h.apply_candidate(&[ch(FAN2, 140)], now).unwrap();
        h.promote_candidate(now).unwrap();
        let s = seq(&h);
        set_temp(&rack, 98.0);
        h.tick(now + secs(4));
        assert_eq!(trips(&h, s), 1, "{:?}", new_kinds(&h, s));
    }

    #[test]
    fn cooling_unreadable_count_restarts_after_a_readable_tick() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        let now = Instant::now();
        set_unreadable(&rack, true);
        ticks(&mut h, now, 2);
        set_unreadable(&rack, false);
        h.tick(now + secs(2));
        set_unreadable(&rack, true);
        ticks(&mut h, now + secs(3), 2);
        assert_eq!(hw(&rack, FAN1), 120);
        h.tick(now + secs(5));
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
    }

    #[test]
    fn cooling_stays_while_unreadable_during_sleep_or_reapply() {
        for sleeping in [true, false] {
            let (mut h, rack, _dir) = slowed(&[FAN1]);
            let now = Instant::now();
            set_unreadable(&rack, true);
            ticks(&mut h, now, 2);
            h.sleeping = sleeping;
            h.reapply_pending = !sleeping;
            ticks(&mut h, now + secs(2), 5);
            assert_eq!(hw(&rack, FAN1), 120, "{sleeping}");
            h.sleeping = false;
            h.reapply_pending = false;
            ticks(&mut h, now + secs(7), 2);
            assert_eq!(hw(&rack, FAN1), 120, "{sleeping}");
            h.tick(now + secs(9));
            assert_eq!(hw(&rack, FAN1), FAN_FACTORY, "{sleeping}");
        }
    }

    #[test]
    fn measured_overheat_restores_cooling_on_the_first_tick_even_asleep() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        h.sleeping = true;
        h.reapply_pending = true;
        set_temp(&rack, 98.0);
        h.tick(Instant::now());
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
    }

    #[test]
    fn unreadable_temperature_reverts_a_cooling_candidate_at_once() {
        let (mut h, rack, _dir) = cooled();
        let now = Instant::now();
        h.apply_candidate(&[ch(FAN1, 120)], now).unwrap();
        h.sleeping = true;
        set_unreadable(&rack, true);
        h.tick(now + secs(1));
        assert!(!h.status().candidate_active);
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
    }

    #[test]
    fn owed_cooling_restore_keeps_the_overheat_exception_without_consent() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        let now = Instant::now();
        h.consent_required = true;
        rack.lock().unwrap().refused = vec![k(FAN1)];
        set_temp(&rack, 98.0);
        h.tick(now);
        rack.lock().unwrap().refused.clear();
        set_temp(&rack, 50.0);
        let s = seq(&h);
        h.tick(now + secs(1));
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
        assert_eq!(
            new_kinds(&h, s),
            vec![EventKind::CoolingRestored {
                knobs: vec![k(FAN1)],
                emergency: CoolingEmergency::Overheat,
                without_consent: true,
            }]
        );
    }

    fn saved_failures(dir: &TempDir) -> BTreeMap<KnobId, Vec<i32>> {
        let bytes = fs::read(state(dir).join(store::FAILURES)).unwrap();
        let file: crate::store::FailuresFile = serde_json::from_slice(&bytes).unwrap();
        file.values
    }

    #[test]
    fn measured_overheat_records_cooling_values_below_factory_as_failures() {
        let (mut h, rack, dir) = slowed(&[FAN1]);
        let now = Instant::now();
        h.apply_candidate(&[ch(FAN1, 100), ch(FAN2, 200)], now)
            .unwrap();
        set_temp(&rack, 98.0);
        h.tick(now + secs(1));
        // Both what was on the hardware and what LKG held; nothing for the
        // knob at or above factory.
        let expected = BTreeMap::from([(k(FAN1), vec![100, 120])]);
        assert_eq!(h.failures, expected);
        assert_eq!(saved_failures(&dir), expected);

        set_temp(&rack, 50.0);
        for value in [100, 120, 132] {
            assert!(
                matches!(
                    h.apply_candidate(&[ch(FAN1, value)], now),
                    Err(ApiError::KnobRejected {
                        rejection: Rejection::MarginTooSmall { failed_at: 120, .. },
                        ..
                    })
                ),
                "{value}"
            );
        }
        h.apply_candidate(&[ch(FAN1, 133)], now).unwrap();
    }

    #[test]
    fn unreadable_temperature_records_no_cooling_failure() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        set_unreadable(&rack, true);
        ticks(&mut h, Instant::now(), 3);
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
        assert!(h.failures.is_empty());
    }

    #[test]
    fn cooling_factory_stays_allowed_after_a_failure_next_to_it() {
        let (mut h, rack, _dir) = slowed(&[FAN1]);
        let now = Instant::now();
        h.apply_candidate(&[ch(FAN1, 145)], now).unwrap();
        h.promote_candidate(now).unwrap();
        set_temp(&rack, 98.0);
        h.tick(now + secs(1));
        set_temp(&rack, 50.0);

        h.apply_candidate(&[ch(FAN1, 200)], now).unwrap();
        h.promote_candidate(now).unwrap();
        assert!(h.apply_candidate(&[ch(FAN1, 149)], now).is_err());
        h.apply_candidate(&[ch(FAN1, FAN_FACTORY)], now).unwrap();
        h.promote_candidate(now).unwrap();
        assert_eq!(lkg_of(&h, FAN1), FAN_FACTORY);
        h.factory_reset().unwrap();
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
    }

    #[test]
    fn unsaved_cooling_failures_are_saved_on_a_later_tick() {
        let (mut h, rack, dir) = slowed(&[FAN1]);
        let path = state(&dir).join(store::FAILURES);
        fs::create_dir_all(path.join("in_the_way")).unwrap();
        let now = Instant::now();
        set_temp(&rack, 98.0);
        h.tick(now);
        fs::remove_dir_all(&path).unwrap();
        set_temp(&rack, 50.0);
        h.tick(now + secs(1));
        assert_eq!(saved_failures(&dir)[&k(FAN1)], vec![120]);
    }

    /// An hwd that keeps FAN1 at `value` and everything else at factory.
    fn keeping(value: i32) -> (Hwd, Shared, TempDir) {
        let (mut h, rack, dir) = cooled();
        let now = Instant::now();
        h.apply_candidate(&[ch(FAN1, value)], now).unwrap();
        h.promote_candidate(now).unwrap();
        rack.lock().unwrap().writes.clear();
        (h, rack, dir)
    }

    #[test]
    fn a_refused_restore_is_not_undone_by_the_resume() {
        let (mut h, rack, dir) = slowed(&[FAN1]);
        let now = Instant::now();
        {
            let mut rack = rack.lock().unwrap();
            rack.refused = vec![k(FAN1)];
            rack.temp_c = 98.0;
        }
        h.tick(now);
        assert_eq!(hw(&rack, FAN1), 120);
        assert_eq!(lkg_of(&h, FAN1), 120);
        assert!(h.cooling_owed.is_some());

        // Asleep, the firmware puts its own curve back; awake again the
        // device takes writes and it is still hot.
        h.prepare_for_sleep();
        {
            let mut rack = rack.lock().unwrap();
            rack.refused.clear();
            rack.values.insert(k(FAN1), FAN_FACTORY);
            rack.writes.clear();
        }
        h.resume_after_sleep(now + secs(2));
        // The 120 that overheated is never written again.
        assert!(
            rack.lock()
                .unwrap()
                .writes
                .iter()
                .all(|(_, v)| *v == FAN_FACTORY),
            "{:?}",
            rack.lock().unwrap().writes
        );
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
        assert_eq!(lkg_of(&h, FAN1), FAN_FACTORY);
        assert_eq!(saved_lkg(&dir, FAN1), FAN_FACTORY);
        // The restore stays owed until the next tick has verified it.
        assert!(h.cooling_owed.is_some());
        h.tick(now + secs(3));
        assert!(h.cooling_owed.is_none());
        assert_eq!(hw(&rack, FAN1), FAN_FACTORY);
    }

    #[test]
    fn a_raised_fan_is_not_slowed_by_an_overheat() {
        let (mut h, rack, _dir) = keeping(214);
        let s = seq(&h);
        set_temp(&rack, 98.0);
        let now = Instant::now();
        ticks(&mut h, now, 3);
        assert_eq!(hw(&rack, FAN1), 214);
        assert_eq!(lkg_of(&h, FAN1), 214);
        assert!(rack.lock().unwrap().writes.is_empty());
        // The temperature check still ran, and the trip is on record.
        let new = new_kinds(&h, s);
        assert_eq!(new, vec![overheat(&[])], "{new:?}");
        assert!(rack.lock().unwrap().reads > 0);
        assert!(h.failures.is_empty());
    }

    #[test]
    fn a_raised_fan_is_not_slowed_when_the_temperature_stays_unreadable() {
        let (mut h, rack, _dir) = keeping(214);
        set_unreadable(&rack, true);
        ticks(&mut h, Instant::now(), 5);
        assert_eq!(hw(&rack, FAN1), 214);
        assert!(rack.lock().unwrap().writes.is_empty());
    }

    #[test]
    fn only_the_slow_point_is_restored_next_to_a_raised_one() {
        let (mut h, rack, _dir) = keeping(214);
        let now = Instant::now();
        h.apply_candidate(&[ch(FAN2, 120)], now).unwrap();
        h.promote_candidate(now).unwrap();
        rack.lock().unwrap().writes.clear();
        {
            let mut rack = rack.lock().unwrap();
            rack.refused = vec![k(FAN2)];
            rack.temp_c = 98.0;
        }
        h.tick(now + secs(1));
        assert!(h.cooling_owed.is_some());
        // The restore still owed, in its own form, leaves the raised point alone.
        {
            let mut rack = rack.lock().unwrap();
            rack.refused.clear();
            rack.temp_c = 50.0;
        }
        h.tick(now + secs(2));
        assert_eq!((hw(&rack, FAN1), hw(&rack, FAN2)), (214, FAN_FACTORY));
        assert_eq!(rack.lock().unwrap().writes, vec![(k(FAN2), FAN_FACTORY)]);
        assert!(h.cooling_owed.is_none());
    }
}
