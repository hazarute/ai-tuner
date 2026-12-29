//! The loads that a curve-optimizer value has to pass on real hardware before
//! the program keeps it. What the plan leaves out or makes too short is added.

use aituner_schema::PatternKind;

/// A load on one core, and the least time it is run for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreLoad {
    pub kind: PatternKind,
    /// Load and rest by turns, each for half of this.
    pub period_ms: Option<u64>,
    pub minutes: u32,
}

/// The loads for each core whose value changes, one at a time.
pub const CO_CORE_LOADS: [CoreLoad; 3] = [
    CoreLoad {
        kind: PatternKind::CpuSingleCoreLight,
        period_ms: None,
        minutes: 3,
    },
    CoreLoad {
        kind: PatternKind::CpuSingleCoreHeavy,
        period_ms: None,
        minutes: 3,
    },
    CoreLoad {
        kind: PatternKind::CpuTransitions,
        period_ms: Some(2000),
        minutes: 2,
    },
];

/// The least time of the heavy load on all cores, once after the others.
pub const CO_ALL_CORE_MINUTES: u32 = 5;
