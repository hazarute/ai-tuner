//! Stress patterns and their serializable results.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Pattern {
    SingleCoreLight {
        cpu: u32,
    },
    SingleCoreHeavy {
        cpu: u32,
    },
    /// An empty list means all available CPUs.
    AllCoreHeavy {
        cpus: Vec<u32>,
    },
    Transitions {
        cpu: u32,
        period_ms: u64,
    },
    Idle,
}

impl Pattern {
    /// The CPU of a pattern that loads just one.
    pub(crate) fn single_cpu(&self) -> Option<u32> {
        match self {
            Pattern::SingleCoreLight { cpu }
            | Pattern::SingleCoreHeavy { cpu }
            | Pattern::Transitions { cpu, .. } => Some(*cpu),
            Pattern::AllCoreHeavy { cpus } => match cpus[..] {
                [cpu] => Some(cpu),
                _ => None,
            },
            Pattern::Idle => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mismatch {
    pub cpu: u32,
    pub workload: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StressReport {
    pub pattern: Pattern,
    pub ran_ms: u64,
    pub iterations: u64,
    /// True total of failed verifications; `mismatches` keeps only the first few per CPU.
    pub mismatch_count: u64,
    pub mismatches: Vec<Mismatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum StressError {
    #[error("invalid cpu: {0}")]
    InvalidCpu(u32),
    #[error("duration must not be zero")]
    ZeroDuration,
    #[error("transition period must not be zero")]
    ZeroPeriod,
    /// A worker could not be started or pinned to its CPU. The other workers
    /// were stopped; `partial` holds everything found up to that point.
    #[error("cpu affinity: {message}")]
    Affinity {
        message: String,
        partial: Box<StressReport>,
    },
    /// The load crashed, which an unstable CPU makes it do: a worker panicked,
    /// or its process died of a signal that a CPU raises. `cpu` is the logical
    /// CPU it ran on, where one is known; `partial` holds everything found up
    /// to that point.
    #[error("the load crashed: {how}")]
    Crashed {
        cpu: Option<u32>,
        how: String,
        partial: Box<StressReport>,
    },
    /// The process of the load could not be run, was ended from outside or
    /// told nothing. That says nothing about the CPU.
    #[error("the process of the load: {0}")]
    Child(String),
}
