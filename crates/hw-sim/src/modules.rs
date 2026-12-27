//! Simulated CPU and GPU modules.
//!
//! The knob values below are placeholders; the Ryzen and NVIDIA modules
//! will set the real ones.

use std::sync::{Arc, Mutex};

use aituner_hw_api::{HwError, HwModule};
use aituner_schema::{Direction, KnobId, KnobSpec, MetricId, Sample, ThermalLimit, Unit};

use crate::{SimState, lock};

/// Parses an identifier the simulator itself defines.
pub(crate) fn id<T: std::str::FromStr>(s: &str) -> T
where
    T::Err: std::fmt::Debug,
{
    s.parse().expect("simulator identifiers are valid")
}

pub(crate) fn co_knob_id(core: u8) -> KnobId {
    id(&format!("cpu.co.core{core}"))
}

struct SpecDef {
    knob: KnobId,
    unit: Unit,
    step: i32,
    hw: (i32, i32),
    safe: (i32, i32),
    max_delta: i32,
    stable: Direction,
    margin: u32,
    highest_only: bool,
    never_above_factory: bool,
}

impl SpecDef {
    fn build(self) -> KnobSpec {
        KnobSpec {
            id: self.knob,
            unit: self.unit,
            step: self.step,
            hw_min: self.hw.0,
            hw_max: self.hw.1,
            safe_min: self.safe.0,
            safe_max: self.safe.1,
            max_delta_per_change: self.max_delta,
            stable_direction: self.stable,
            min_margin_steps: self.margin,
            above_factory_requires_highest_performance: self.highest_only,
            never_above_factory: self.never_above_factory,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }
    }
}

/// CPU knobs with their factory values.
pub(crate) fn cpu_knobs(cores: u8) -> Vec<(KnobSpec, i32)> {
    let mut v: Vec<_> = (0..cores)
        .map(|c| {
            let s = SpecDef {
                knob: co_knob_id(c),
                unit: Unit::Step,
                step: 1,
                hw: (-50, 30),
                safe: (-40, 10),
                max_delta: 5,
                stable: Direction::Increase,
                margin: 3,
                highest_only: false,
                never_above_factory: false,
            }
            .build();
            (s, 0)
        })
        .collect();
    v.push((
        SpecDef {
            knob: id("cpu.boost_override_mhz"),
            unit: Unit::Mhz,
            step: 25,
            hw: (0, 200),
            safe: (0, 200),
            max_delta: 50,
            stable: Direction::Decrease,
            margin: 1,
            highest_only: true,
            never_above_factory: false,
        }
        .build(),
        0,
    ));
    v
}

/// GPU knobs with their factory values.
pub(crate) fn gpu_knobs() -> Vec<(KnobSpec, i32)> {
    vec![
        (
            SpecDef {
                knob: id("gpu.power_limit_w"),
                unit: Unit::Watt,
                step: 1,
                hw: (100, 314),
                safe: (100, 314),
                max_delta: 30,
                stable: Direction::Decrease,
                margin: 1,
                highest_only: true,
                never_above_factory: true,
            }
            .build(),
            285,
        ),
        (
            SpecDef {
                knob: id("gpu.clock_offset_mhz"),
                unit: Unit::Mhz,
                step: 15,
                hw: (-495, 495),
                safe: (-300, 300),
                max_delta: 60,
                stable: Direction::Decrease,
                margin: 2,
                highest_only: false,
                never_above_factory: false,
            }
            .build(),
            0,
        ),
    ]
}

/// CPU telemetry metrics with their default values.
pub(crate) fn cpu_metrics(cores: u8) -> Vec<(MetricId, f64)> {
    let mut v = vec![(id("cpu.temp_c"), 45.0), (id("cpu.package_w"), 30.0)];
    v.extend((0..cores).map(|c| (id(&format!("cpu.core{c}.freq_mhz")), 5000.0)));
    v
}

/// GPU telemetry metrics with their default values.
pub(crate) fn gpu_metrics() -> Vec<(MetricId, f64)> {
    vec![
        (id("gpu.temp_c"), 40.0),
        (id("gpu.power_w"), 25.0),
        (id("gpu.clock_mhz"), 210.0),
    ]
}

/// Behaviour shared by the simulated modules.
struct Common {
    state: Arc<Mutex<SimState>>,
    name: &'static str,
    hardware_id: String,
    writable: bool,
    specs: Vec<KnobSpec>,
    metrics: Vec<MetricId>,
    limits: Vec<ThermalLimit>,
}

impl Common {
    fn spec(&self, knob: &KnobId) -> Option<&KnobSpec> {
        self.specs.iter().find(|s| &s.id == knob)
    }

    fn knobs(&self) -> Vec<KnobSpec> {
        if self.writable {
            self.specs.clone()
        } else {
            Vec::new()
        }
    }

    fn read_knob(&self, knob: &KnobId) -> Result<i32, HwError> {
        if !self.writable || self.spec(knob).is_none() {
            return Err(HwError::UnknownKnob(knob.clone()));
        }
        Ok(lock(&self.state).knobs[knob])
    }

    fn write_knob(&self, knob: &KnobId, value: i32) -> Result<(), HwError> {
        if !self.writable {
            return Err(HwError::NotWritable);
        }
        let spec = self
            .spec(knob)
            .ok_or_else(|| HwError::UnknownKnob(knob.clone()))?;
        let mut st = lock(&self.state);
        if st.fail_writes {
            return Err(HwError::Device("simulated write failure".into()));
        }
        if value < spec.hw_min || value > spec.hw_max {
            return Err(HwError::Device(format!(
                "{value} outside hardware range {}..={} of {knob}",
                spec.hw_min, spec.hw_max
            )));
        }
        if !st.ignore_writes.contains(knob) {
            st.knobs.insert(knob.clone(), value);
        }
        Ok(())
    }

    fn telemetry(&self) -> Result<Vec<Sample>, HwError> {
        let st = lock(&self.state);
        if st.fail_telemetry {
            return Err(HwError::Device("simulated telemetry failure".into()));
        }
        Ok(self
            .metrics
            .iter()
            .map(|m| Sample {
                metric: m.clone(),
                value: st.metrics[m],
            })
            .collect())
    }
}

macro_rules! sim_module {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        pub struct $name(Common);

        impl HwModule for $name {
            fn name(&self) -> &str {
                self.0.name
            }
            fn hardware_id(&self) -> String {
                self.0.hardware_id.clone()
            }
            fn real_hardware(&self) -> bool {
                false
            }
            fn writable(&self) -> bool {
                self.0.writable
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
                self.0.limits.clone()
            }
        }
    };
}

sim_module!(
    /// Simulated CPU with one Curve Optimizer knob per core and a boost
    /// override.
    SimCpu
);

sim_module!(
    /// Simulated GPU with power limit and clock offset knobs.
    SimGpu
);

impl SimCpu {
    pub(crate) fn new(state: Arc<Mutex<SimState>>, cores: u8, writable: bool) -> Self {
        Self(Common {
            state,
            name: "sim-cpu",
            hardware_id: format!("sim-cpu:{cores}c"),
            writable,
            specs: cpu_knobs(cores).into_iter().map(|(s, _)| s).collect(),
            metrics: cpu_metrics(cores).into_iter().map(|(m, _)| m).collect(),
            limits: vec![ThermalLimit {
                metric: id("cpu.temp_c"),
                max_c: 95.0,
            }],
        })
    }
}

impl SimGpu {
    pub(crate) fn new(state: Arc<Mutex<SimState>>, writable: bool) -> Self {
        Self(Common {
            state,
            name: "sim-gpu",
            hardware_id: "sim-gpu".into(),
            writable,
            specs: gpu_knobs().into_iter().map(|(s, _)| s).collect(),
            metrics: gpu_metrics().into_iter().map(|(m, _)| m).collect(),
            limits: vec![ThermalLimit {
                metric: id("gpu.temp_c"),
                max_c: 87.0,
            }],
        })
    }
}
