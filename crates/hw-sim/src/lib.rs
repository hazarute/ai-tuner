//! Simulated hardware for developing and testing the safety layer.

mod config;
mod faults;
mod modules;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aituner_hw_api::HwModule;
use aituner_schema::{KnobId, MetricId};

pub use config::{DEFAULT_INSTABILITY_THRESHOLD, SimConfig};
pub use faults::{SimFault, SimLoad};
pub use modules::{SimCpu, SimGpu};

use faults::SplitMix64;

/// State shared by the simulated modules and [`SimHandle`]: what the
/// simulated chips hold.
pub(crate) struct SimState {
    pub(crate) knobs: BTreeMap<KnobId, i32>,
    /// The values the knobs held when the simulator was built.
    pub(crate) factory: BTreeMap<KnobId, i32>,
    pub(crate) metrics: BTreeMap<MetricId, f64>,
    pub(crate) ignore_writes: BTreeSet<KnobId>,
    pub(crate) fail_writes: bool,
    pub(crate) fail_telemetry: bool,
    pub(crate) cpu_cores: u8,
    pub(crate) co_ids: Vec<KnobId>,
    pub(crate) thresholds: Vec<i32>,
    pub(crate) rng: SplitMix64,
    pub(crate) carry: Duration,
}

impl SimState {
    pub(crate) fn threshold(&self, core: u8) -> i32 {
        self.thresholds
            .get(usize::from(core))
            .copied()
            .unwrap_or(DEFAULT_INSTABILITY_THRESHOLD)
    }
}

/// Locks the shared state. A poisoned lock is recovered: the state holds
/// only plain values that stay consistent between statements.
pub(crate) fn lock(state: &Mutex<SimState>) -> MutexGuard<'_, SimState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Test-side control of the simulated hardware. Clones share state with
/// each other and with the modules returned by [`build`].
#[derive(Clone)]
pub struct SimHandle(Arc<Mutex<SimState>>);

impl SimHandle {
    /// Value the simulated hardware holds for `knob`. An ignored write
    /// leaves it unchanged.
    ///
    /// # Panics
    /// If the simulator has no such knob.
    pub fn value(&self, knob: &KnobId) -> i32 {
        let v = lock(&self.0).knobs.get(knob).copied();
        v.unwrap_or_else(|| panic!("simulator has no knob {knob}"))
    }

    /// Puts every knob back to the value it held when the simulator was
    /// built, like hardware that lost its settings.
    pub fn reset_to_factory(&self) {
        let mut st = lock(&self.0);
        st.knobs = st.factory.clone();
    }

    /// Sets the value a telemetry metric reports.
    ///
    /// # Panics
    /// If `value` is not finite or the simulator has no such metric.
    pub fn set_metric(&self, metric: &str, value: f64) {
        assert!(
            value.is_finite(),
            "metric {metric} must be finite, got {value}"
        );
        let id: MetricId = metric
            .parse()
            .unwrap_or_else(|e| panic!("invalid metric id: {e}"));
        let known = {
            let mut st = lock(&self.0);
            match st.metrics.get_mut(&id) {
                Some(v) => {
                    *v = value;
                    true
                }
                None => false,
            }
        };
        assert!(known, "simulator has no metric {metric}");
    }

    /// When true, every `write_knob` returns `HwError::Device`.
    pub fn set_fail_writes(&self, fail: bool) {
        lock(&self.0).fail_writes = fail;
    }

    /// When true, every `telemetry` returns `HwError::Device`.
    pub fn set_fail_telemetry(&self, fail: bool) {
        lock(&self.0).fail_telemetry = fail;
    }

    /// Advances the fault model by `dt` under `load`, in 1-second steps.
    /// Sub-second remainders carry into the next call; stepping stops at the
    /// first [`SimFault::Crash`].
    pub fn step_faults(&self, dt: Duration, load: SimLoad) -> Vec<SimFault> {
        faults::step(&mut lock(&self.0), dt, load)
    }
}

/// Builds the simulated modules, in the order `[SimCpu, SimGpu?]`, and a
/// handle sharing their state.
pub fn build(cfg: &SimConfig) -> (Vec<Box<dyn HwModule>>, SimHandle) {
    let mut knobs: BTreeMap<KnobId, i32> = modules::cpu_knobs(cfg.cpu_cores)
        .into_iter()
        .map(|(s, f)| (s.id, f))
        .collect();
    let mut metrics: BTreeMap<MetricId, f64> =
        modules::cpu_metrics(cfg.cpu_cores).into_iter().collect();
    if cfg.gpu {
        knobs.extend(modules::gpu_knobs().into_iter().map(|(s, f)| (s.id, f)));
        metrics.extend(modules::gpu_metrics());
    }
    let state = Arc::new(Mutex::new(SimState {
        factory: knobs.clone(),
        knobs,
        metrics,
        ignore_writes: cfg.ignore_writes.iter().cloned().collect(),
        fail_writes: false,
        fail_telemetry: false,
        cpu_cores: cfg.cpu_cores,
        co_ids: (0..cfg.cpu_cores).map(modules::co_knob_id).collect(),
        thresholds: cfg.instability_threshold.clone(),
        rng: SplitMix64::new(cfg.seed),
        carry: Duration::ZERO,
    }));

    let mut mods: Vec<Box<dyn HwModule>> = vec![Box::new(SimCpu::new(
        Arc::clone(&state),
        cfg.cpu_cores,
        cfg.writable,
    ))];
    if cfg.gpu {
        mods.push(Box::new(SimGpu::new(Arc::clone(&state), cfg.writable)));
    }
    (mods, SimHandle(state))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use aituner_hw_api::HwError;
    use aituner_schema::{Direction, KnobId, Unit};

    use super::*;

    fn k(s: &str) -> KnobId {
        s.parse().unwrap()
    }

    fn cpu(
        mods: &mut [Box<dyn aituner_hw_api::HwModule>],
    ) -> &mut Box<dyn aituner_hw_api::HwModule> {
        &mut mods[0]
    }

    #[test]
    fn reset_to_factory_restores_every_knob() {
        let (mut mods, handle) = build(&SimConfig::default());
        let before: Vec<i32> = [k("cpu.co.core3"), k("gpu.power_limit_w")]
            .iter()
            .map(|id| handle.value(id))
            .collect();
        mods[0].write_knob(&k("cpu.co.core3"), -7).unwrap();
        mods[1]
            .write_knob(&k("gpu.power_limit_w"), before[1] - 10)
            .unwrap();
        assert_ne!(handle.value(&k("cpu.co.core3")), before[0]);
        handle.reset_to_factory();
        assert_eq!(handle.value(&k("cpu.co.core3")), before[0]);
        assert_eq!(handle.value(&k("gpu.power_limit_w")), before[1]);
    }

    #[test]
    fn default_sim_exposes_knobs() {
        let (mods, _) = build(&SimConfig::default());
        let ids: Vec<_> = mods
            .iter()
            .flat_map(|m| m.knobs())
            .map(|k| k.id.to_string())
            .collect();
        assert!(ids.contains(&"cpu.co.core7".into()) && ids.contains(&"gpu.power_limit_w".into()));
        assert_eq!(ids.len(), 8 + 1 + 2);
    }

    #[test]
    fn module_identity_and_order() {
        let (mods, _) = build(&SimConfig::default());
        assert_eq!(mods.len(), 2);
        assert_eq!(mods[0].hardware_id(), "sim-cpu:8c");
        assert_eq!(mods[1].hardware_id(), "sim-gpu");
        assert!(mods.iter().all(|m| m.writable()));

        let (mods, _) = build(&SimConfig {
            gpu: false,
            ..SimConfig::default()
        });
        assert_eq!(mods.len(), 1);
    }

    #[test]
    fn knob_table_matches_spec() {
        let (mut mods, _) = build(&SimConfig::default());
        // id, unit, step, hw, safe, max_delta, stable, margin, highest_only, never_above, readback, factory
        let table = [
            (
                "cpu.co.core0",
                Unit::Step,
                1,
                (-50, 30),
                (-40, 10),
                5,
                Direction::Increase,
                3,
                false,
                false,
                true,
                0,
            ),
            (
                "cpu.co.core7",
                Unit::Step,
                1,
                (-50, 30),
                (-40, 10),
                5,
                Direction::Increase,
                3,
                false,
                false,
                true,
                0,
            ),
            (
                "cpu.boost_override_mhz",
                Unit::Mhz,
                25,
                (0, 200),
                (0, 200),
                50,
                Direction::Decrease,
                1,
                true,
                false,
                true,
                0,
            ),
            (
                "gpu.power_limit_w",
                Unit::Watt,
                1,
                (100, 314),
                (100, 314),
                30,
                Direction::Decrease,
                1,
                true,
                true,
                true,
                285,
            ),
            (
                "gpu.clock_offset_mhz",
                Unit::Mhz,
                15,
                (-495, 495),
                (-300, 300),
                60,
                Direction::Decrease,
                2,
                false,
                false,
                true,
                0,
            ),
        ];
        let specs: Vec<_> = mods.iter().flat_map(|m| m.knobs()).collect();
        for (
            id,
            unit,
            step,
            hw,
            safe,
            delta,
            dir,
            margin,
            highest_only,
            never_above,
            readback,
            factory,
        ) in table
        {
            let s = specs
                .iter()
                .find(|s| s.id.as_str() == id)
                .unwrap_or_else(|| panic!("{id}"));
            assert_eq!(s.unit, unit, "{id}");
            assert_eq!(s.step, step, "{id}");
            assert_eq!((s.hw_min, s.hw_max), hw, "{id}");
            assert_eq!((s.safe_min, s.safe_max), safe, "{id}");
            assert_eq!(s.max_delta_per_change, delta, "{id}");
            assert_eq!(s.stable_direction, dir, "{id}");
            assert_eq!(s.min_margin_steps, margin, "{id}");
            assert_eq!(
                s.above_factory_requires_highest_performance, highest_only,
                "{id}"
            );
            assert_eq!(s.never_above_factory, never_above, "{id}");
            assert!(!s.factory_on_overheat, "{id}");
            assert_eq!(s.label, None, "{id}");
            assert_eq!(s.readback, readback, "{id}");
            let m = if id.starts_with("cpu.") { 0 } else { 1 };
            assert_eq!(mods[m].read_knob(&k(id)).unwrap(), factory, "{id}");
        }
    }

    #[test]
    fn telemetry_defaults_and_limits() {
        let (mut mods, _) = build(&SimConfig::default());
        let all: Vec<_> = mods
            .iter_mut()
            .flat_map(|m| m.telemetry().unwrap())
            .map(|s| (s.metric.to_string(), s.value))
            .collect();
        let get = |n: &str| {
            all.iter()
                .find(|(m, _)| m == n)
                .unwrap_or_else(|| panic!("{n}"))
                .1
        };
        assert_eq!(get("cpu.temp_c"), 45.0);
        assert_eq!(get("cpu.package_w"), 30.0);
        assert_eq!(get("cpu.core0.freq_mhz"), 5000.0);
        assert_eq!(get("cpu.core7.freq_mhz"), 5000.0);
        assert_eq!(get("gpu.temp_c"), 40.0);
        assert_eq!(get("gpu.power_w"), 25.0);
        assert_eq!(get("gpu.clock_mhz"), 210.0);
        assert_eq!(all.len(), 2 + 8 + 3);
        assert!(all.iter().all(|(_, v)| v.is_finite()));

        let limits: Vec<_> = mods
            .iter()
            .flat_map(|m| m.thermal_limits())
            .map(|l| (l.metric.to_string(), l.max_c))
            .collect();
        assert_eq!(
            limits,
            vec![
                ("cpu.temp_c".to_string(), 95.0),
                ("gpu.temp_c".to_string(), 87.0)
            ]
        );
    }

    #[test]
    fn write_then_read() {
        let (mut mods, h) = build(&SimConfig::default());
        let id = k("cpu.co.core3");
        cpu(&mut mods).write_knob(&id, -5).unwrap();
        assert_eq!(cpu(&mut mods).read_knob(&id).unwrap(), -5);
        assert_eq!(h.value(&id), -5);
    }

    #[test]
    fn unknown_knob_errors() {
        let (mut mods, _) = build(&SimConfig::default());
        let gpu_knob = k("gpu.power_limit_w");
        assert_eq!(
            cpu(&mut mods).write_knob(&gpu_knob, 200),
            Err(HwError::UnknownKnob(gpu_knob.clone()))
        );
        assert_eq!(
            cpu(&mut mods).read_knob(&gpu_knob),
            Err(HwError::UnknownKnob(gpu_knob))
        );
    }

    #[test]
    fn write_outside_hw_range_errors_without_clamping() {
        let (mut mods, h) = build(&SimConfig::default());
        let id = k("cpu.co.core1");
        assert!(matches!(
            cpu(&mut mods).write_knob(&id, -51),
            Err(HwError::Device(_))
        ));
        assert_eq!(h.value(&id), 0);
    }

    #[test]
    fn ignored_write_returns_ok_but_keeps_value() {
        let (mut mods, h) = build(&SimConfig {
            ignore_writes: vec![k("cpu.co.core2")],
            ..SimConfig::default()
        });
        let id = k("cpu.co.core2");
        assert_eq!(cpu(&mut mods).write_knob(&id, -5), Ok(()));
        assert_eq!(cpu(&mut mods).read_knob(&id).unwrap(), 0);
        assert_eq!(h.value(&id), 0);
    }

    #[test]
    fn fail_writes_errors() {
        let (mut mods, h) = build(&SimConfig::default());
        h.set_fail_writes(true);
        let id = k("cpu.co.core0");
        assert!(matches!(
            cpu(&mut mods).write_knob(&id, -5),
            Err(HwError::Device(_))
        ));
        assert_eq!(h.value(&id), 0);
        h.set_fail_writes(false);
        assert_eq!(cpu(&mut mods).write_knob(&id, -5), Ok(()));
    }

    #[test]
    fn fail_telemetry_errors() {
        let (mut mods, h) = build(&SimConfig::default());
        h.set_fail_telemetry(true);
        for m in mods.iter_mut() {
            assert!(matches!(m.telemetry(), Err(HwError::Device(_))));
        }
        h.set_fail_telemetry(false);
        assert!(mods.iter_mut().all(|m| m.telemetry().is_ok()));
    }

    #[test]
    fn unsupported_mode_has_no_knobs() {
        let (mut mods, _) = build(&SimConfig {
            writable: false,
            ..SimConfig::default()
        });
        for m in mods.iter_mut() {
            assert!(!m.writable());
            assert!(m.knobs().is_empty());
            assert!(!m.telemetry().unwrap().is_empty());
        }
        assert_eq!(
            cpu(&mut mods).write_knob(&k("cpu.co.core0"), -5),
            Err(HwError::NotWritable)
        );
    }

    #[test]
    fn set_metric_shows_in_telemetry() {
        let (mut mods, h) = build(&SimConfig::default());
        h.set_metric("cpu.temp_c", 99.0);
        let t = cpu(&mut mods).telemetry().unwrap();
        let s = t
            .iter()
            .find(|s| s.metric.as_str() == "cpu.temp_c")
            .unwrap();
        assert_eq!(s.value, 99.0);
    }

    #[test]
    #[should_panic]
    fn set_metric_rejects_non_finite() {
        let (_, h) = build(&SimConfig::default());
        h.set_metric("cpu.temp_c", f64::NAN);
    }

    #[test]
    fn config_deserializes_with_defaults() {
        let cfg: SimConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg, SimConfig::default());
        assert_eq!(cfg.cpu_cores, 8);
        assert!(cfg.gpu && cfg.writable);
        assert!(cfg.ignore_writes.is_empty());
        assert_eq!(cfg.instability_threshold, vec![-25; 8]);
        assert_eq!(cfg.seed, 1);

        let cfg: SimConfig =
            serde_json::from_str(r#"{"cpu_cores":4,"ignore_writes":["cpu.co.core1"]}"#).unwrap();
        let (mods, _) = build(&cfg);
        assert_eq!(mods[0].hardware_id(), "sim-cpu:4c");
        let co = mods[0]
            .knobs()
            .iter()
            .filter(|s| s.id.as_str().starts_with("cpu.co."))
            .count();
        assert_eq!(co, 4);
    }

    #[test]
    fn faults_none_above_threshold() {
        let (mut mods, h) = build(&SimConfig::default());
        cpu(&mut mods).write_knob(&k("cpu.co.core0"), -20).unwrap();
        let f = h.step_faults(
            Duration::from_secs(10_000),
            SimLoad::SingleCoreLight { core: 0 },
        );
        assert!(f.is_empty());
    }

    #[test]
    fn faults_appear_below_threshold() {
        let (mut mods, h) = build(&SimConfig::default());
        cpu(&mut mods).write_knob(&k("cpu.co.core0"), -30).unwrap();
        let f = h.step_faults(
            Duration::from_secs(3_600),
            SimLoad::SingleCoreLight { core: 0 },
        );
        assert!(f.contains(&SimFault::Mce { core: 0 }), "{f:?}");
    }

    #[test]
    fn faults_crash_far_below_threshold() {
        let (mut mods, h) = build(&SimConfig::default());
        cpu(&mut mods).write_knob(&k("cpu.co.core0"), -40).unwrap();
        let f = h.step_faults(
            Duration::from_secs(3_600),
            SimLoad::SingleCoreLight { core: 0 },
        );
        assert_eq!(f.last(), Some(&SimFault::Crash), "{f:?}");
        assert!(!f.contains(&SimFault::Mce { core: 0 }));
    }

    #[test]
    fn faults_use_threshold_fallback_for_missing_cores() {
        let (mut mods, h) = build(&SimConfig {
            cpu_cores: 12,
            instability_threshold: vec![],
            ..SimConfig::default()
        });
        cpu(&mut mods).write_knob(&k("cpu.co.core11"), -20).unwrap();
        assert!(
            h.step_faults(Duration::from_secs(10_000), SimLoad::AllCoreHeavy)
                .is_empty()
        );
        cpu(&mut mods).write_knob(&k("cpu.co.core11"), -30).unwrap();
        assert!(
            !h.step_faults(Duration::from_secs(10_000), SimLoad::AllCoreHeavy)
                .is_empty()
        );
    }

    #[test]
    fn faults_deterministic_by_seed() {
        let run = |seed| {
            let (mut mods, h) = build(&SimConfig {
                seed,
                ..SimConfig::default()
            });
            cpu(&mut mods).write_knob(&k("cpu.co.core0"), -30).unwrap();
            cpu(&mut mods).write_knob(&k("cpu.co.core5"), -28).unwrap();
            let mut out = h.step_faults(Duration::from_secs(1_800), SimLoad::AllCoreHeavy);
            out.extend(h.step_faults(
                Duration::from_secs(1_800),
                SimLoad::SingleCoreLight { core: 0 },
            ));
            out
        };
        let a = run(7);
        assert!(!a.is_empty());
        assert_eq!(a, run(7));
        assert_ne!(a, run(8));
    }

    #[test]
    fn faults_carry_sub_second_remainder() {
        let (mut mods, h) = build(&SimConfig::default());
        cpu(&mut mods).write_knob(&k("cpu.co.core0"), -30).unwrap();
        let mut n = 0;
        for _ in 0..7_200 {
            n += h
                .step_faults(
                    Duration::from_millis(500),
                    SimLoad::SingleCoreLight { core: 0 },
                )
                .len();
        }
        assert!(n > 0);
    }
}
