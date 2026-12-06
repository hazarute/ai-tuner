//! Simulator configuration.

use aituner_schema::KnobId;
use serde::Deserialize;

/// CO threshold used for a core missing from `instability_threshold`.
pub const DEFAULT_INSTABILITY_THRESHOLD: i32 = -25;

/// Configuration of the simulated hardware. Every field is optional when
/// deserializing; missing fields take their default value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SimConfig {
    /// Number of CPU cores, one Curve Optimizer knob each.
    pub cpu_cores: u8,
    /// Whether a simulated GPU module is present.
    pub gpu: bool,
    /// When false, modules expose no knobs and reject writes.
    pub writable: bool,
    /// Knobs whose writes return `Ok` but leave the value unchanged
    /// (simulates the ryzen_smu 0.1.7 bug).
    pub ignore_writes: Vec<KnobId>,
    /// Per-core CO value below which the core becomes unstable. Cores
    /// without an entry use [`DEFAULT_INSTABILITY_THRESHOLD`]; extra entries
    /// are ignored.
    pub instability_threshold: Vec<i32>,
    /// Seed of the fault model's random number generator.
    pub seed: u64,
}

impl Default for SimConfig {
    fn default() -> Self {
        let cpu_cores = 8;
        Self {
            cpu_cores,
            gpu: true,
            writable: true,
            ignore_writes: Vec::new(),
            instability_threshold: vec![DEFAULT_INSTABILITY_THRESHOLD; usize::from(cpu_cores)],
            seed: 1,
        }
    }
}
