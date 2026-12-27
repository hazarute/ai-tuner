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
    Sleep,
}

/// Why hwd put the cooling knobs back to factory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoolingEmergency {
    /// A measured temperature was above its limit.
    Overheat,
    /// A limited temperature could not be read.
    TemperatureUnreadable,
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
        /// Values below factory that cooling knobs held, on the hardware or
        /// in LKG, when the limit tripped. Each is now a failure point.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        cooling: BTreeMap<KnobId, Vec<i32>>,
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
    /// A state file belongs to a different hardware id and was ignored.
    StateForOtherHardware {
        file: String,
    },
    ChangeRejected {
        error: ApiError,
    },
    /// The previous boot's kernel log held machine-check or GPU driver errors.
    /// `samples` carries at most five example lines.
    KernelErrorsInPreviousBoot {
        mce: u32,
        nvidia_xid: u32,
        samples: Vec<String>,
    },
    /// The computer shut down uncleanly while no candidate was on the
    /// hardware. `lkg_is_factory` tells whether the values it ran on were
    /// factory values.
    UncleanBootAtLkg {
        lkg_is_factory: bool,
    },
    /// A knob's saved factory value lies outside its safe or hardware range,
    /// so the knob is hidden for this run.
    FactoryOutOfRange {
        knob: KnobId,
        factory: i32,
        min: i32,
        max: i32,
    },
    /// A knob's saved last-known-good value is invalid for this run and was
    /// reset to factory.
    LkgOutOfRange {
        knob: KnobId,
        lkg: i32,
    },
    /// Factory values are missing after hardware was already written in this
    /// boot; a reboot is needed before tuning can continue.
    RestartNeeded {
        reason: String,
    },
    /// BIOS lowered a limit (a knob that never exceeds factory, or only under
    /// `highest_performance`) below the stored factory value; this run takes
    /// `now` as its factory value.
    BiosLimitLowered {
        knob: KnobId,
        factory: i32,
        now: i32,
    },
    /// Saved last-known-good values of these knobs differ from factory, but
    /// this run does not offer the knobs (the device or its driver is
    /// missing, or a read failed). The values are kept aside and come back
    /// when the knobs are offered again; a factory reset does not reach them.
    SavedValuesNotOffered {
        knobs: Vec<KnobId>,
    },
    /// An emergency, never routine: a temperature limit tripped or could not
    /// be read, and these cooling knobs were written back to factory and
    /// verified.
    CoolingRestored {
        knobs: Vec<KnobId>,
        emergency: CoolingEmergency,
        /// The write was made without risk consent, which only a measured
        /// overheat allows.
        without_consent: bool,
    },
}

/// Kind of hardware error found in a kernel log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KernelErrorKind {
    /// CPU machine check.
    Mce,
    /// NVIDIA driver Xid report; `xid` is the number when it could be read.
    NvidiaXid { xid: Option<u32> },
}

/// One hardware error line found in a kernel log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelError {
    #[serde(flatten)]
    pub kind: KernelErrorKind,
    pub at_unix_ms: u64,
    pub line: String,
    /// Logical CPU number when the line names one.
    #[serde(default)]
    pub cpu: Option<u32>,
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
                | EventKind::KernelErrorsInPreviousBoot { .. }
                | EventKind::UncleanBootAtLkg { .. }
        )
    }
}

/// One entry of the event log. `kind` is written inline next to `seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub at_unix_ms: u64,
    /// The identity of an owned candidate recovered from its crash marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    #[serde(flatten)]
    pub kind: EventKind,
}
