//! Shared data types for AI Tuner.

pub mod error;
pub mod event;
pub mod goal;
pub mod ids;
pub mod ipc;
pub mod knob;
pub mod telemetry;

pub use error::{ApiError, Rejection};
pub use event::{Event, EventKind, KernelError, KernelErrorKind, RevertReason};
pub use goal::{Goal, TestMode};
pub use ids::{IdError, KnobId, MetricId};
pub use ipc::{
    Request, RequestEnvelope, Response, ResponseBody, ResponseEnvelope, Status, WatchdogStatus,
};
pub use knob::{Direction, KnobChange, KnobSpec, KnobState, Unit};
pub use telemetry::{Sample, ThermalLimit};

/// Version of the hwd IPC protocol.
pub const IPC_VERSION: u32 = 1;
/// Schema identifier of a tuning plan document.
pub const PLAN_SCHEMA: &str = "aituner.plan/1";
/// Schema identifier of a decision document.
pub const DECISION_SCHEMA: &str = "aituner.decision/1";
