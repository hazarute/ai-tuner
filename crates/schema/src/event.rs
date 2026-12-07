//! Event log entries produced by hwd.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::goal::Goal;
use crate::ids::{KnobId, MetricId};

/// Why a candidate setting was taken back to last-known-good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevertReason {
    Requested,
    MarkedFailed,
    Thermal,
    HeartbeatLost,
    ReadbackMismatch,
    HardwareError,
    Shutdown,
}

/// What happened. Contains `f64`, so only `PartialEq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    CandidateApplied {
        values: BTreeMap<KnobId, i32>,
    },
    CandidatePromoted {
        values: BTreeMap<KnobId, i32>,
    },
    CandidateReverted {
        reason: RevertReason,
    },
    CandidateCrashed {
        values: BTreeMap<KnobId, i32>,
    },
    CandidateDiscardedOnShutdown,
    ReadbackMismatch {
        knob: KnobId,
        wrote: i32,
        read: i32,
    },
    RevertFailed {
        message: String,
    },
    ThermalTrip {
        metric: MetricId,
        value_c: f64,
        limit_c: f64,
    },
    HeartbeatLost,
    FactoryReset,
    GoalChanged {
        from: Option<Goal>,
        to: Goal,
    },
    LimitsSnappedToFactory {
        knobs: Vec<KnobId>,
    },
    BootLoopGuardTripped,
    GuardAcknowledged,
    HardwareChanged {
        expected: String,
        found: String,
    },
    StateCorrupt {
        file: String,
    },
    ChangeRejected {
        error: ApiError,
    },
}

impl EventKind {
    /// Whether this event requires consulting the planner before tuning
    /// continues, regardless of what the current plan schedules.
    pub fn is_mandatory_consult(&self) -> bool {
        matches!(
            self,
            EventKind::CandidateCrashed { .. }
                | EventKind::ReadbackMismatch { .. }
                | EventKind::RevertFailed { .. }
                | EventKind::ThermalTrip { .. }
                | EventKind::GoalChanged { .. }
                | EventKind::BootLoopGuardTripped
                | EventKind::HardwareChanged { .. }
        )
    }
}

/// One entry of the event log. `kind` is written inline next to `seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub at_unix_ms: u64,
    #[serde(flatten)]
    pub kind: EventKind,
}
