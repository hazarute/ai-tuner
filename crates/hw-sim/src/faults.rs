//! Seeded fault model: machine-check errors and crashes caused by an
//! over-aggressive Curve Optimizer value.

use std::time::Duration;

use crate::SimState;

/// Load the simulated machine runs while faults are stepped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimLoad {
    Idle,
    SingleCoreLight { core: u8 },
    AllCoreHeavy,
}

/// A fault produced by the simulated hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimFault {
    /// Corrected machine-check error on one core.
    Mce { core: u8 },
    /// The whole machine crashed.
    Crash,
}

/// Per-second MCE probability per CO step below the threshold.
const MCE_PROB_PER_STEP: f64 = 0.0005;
/// Probability multiplier for the core under `SingleCoreLight` load.
const SINGLE_CORE_LIGHT_FACTOR: f64 = 3.0;
/// Distance below the threshold beyond which a fault is a crash.
const CRASH_GAP: i64 = 5;

/// splitmix64 generator (Steele, Lea, Flood 2014).
#[derive(Debug, Clone)]
pub(crate) struct SplitMix64(u64);

impl SplitMix64 {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform value in `[0, 1)`.
    pub(crate) fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }
}

/// Advances the fault model by `dt` in 1-second steps. Sub-second remainders
/// are carried into the next call. Stepping stops at the first `Crash`.
pub(crate) fn step(st: &mut SimState, dt: Duration, load: SimLoad) -> Vec<SimFault> {
    let mut out = Vec::new();
    st.carry += dt;
    let secs = st.carry.as_secs();
    st.carry -= Duration::from_secs(secs);

    for _ in 0..secs {
        for core in 0..st.cpu_cores {
            let co = st.knobs[&st.co_ids[usize::from(core)]];
            let threshold = st.threshold(core);
            if co >= threshold {
                continue;
            }
            let gap = i64::from(threshold) - i64::from(co);
            let mut p = MCE_PROB_PER_STEP * gap as f64;
            if load == (SimLoad::SingleCoreLight { core }) {
                p *= SINGLE_CORE_LIGHT_FACTOR;
            }
            if st.rng.next_f64() < p {
                if gap > CRASH_GAP {
                    out.push(SimFault::Crash);
                    return out;
                }
                out.push(SimFault::Mce { core });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix64_reference_values() {
        // Reference output of splitmix64 seeded with 0.
        let mut r = SplitMix64::new(0);
        assert_eq!(r.next_u64(), 0xE220_A839_7B1D_CDAF);
        assert_eq!(r.next_u64(), 0x6E78_9E6A_A1B9_65F4);
    }

    #[test]
    fn next_f64_in_unit_interval() {
        let mut r = SplitMix64::new(42);
        for _ in 0..10_000 {
            let x = r.next_f64();
            assert!((0.0..1.0).contains(&x));
        }
    }
}
