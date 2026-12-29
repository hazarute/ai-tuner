//! Shared data types for AI Tuner.

pub mod brain;
pub mod decision;
pub mod error;
pub mod event;
pub mod goal;
pub mod ids;
pub mod ipc;
pub mod knob;
pub mod limits;
pub mod plan;
pub mod telemetry;

pub use brain::{
    BRAIN_IPC_VERSION, BrainError, BrainRequest, BrainRequestEnvelope, BrainResponse,
    BrainResponseBody, BrainResponseEnvelope, BrainStatus, ConsultPace, GainMeasurement, GainStage,
    Language, Stage, TrialMinutes, WaitReason,
};
pub use decision::{DECISION_SCHEMA, Decision, MarkDone};
pub use error::{ApiError, Rejection};
pub use event::{CoolingEmergency, Event, EventKind, KernelError, KernelErrorKind, RevertReason};
pub use goal::{Goal, TestMode};
pub use ids::{IdError, KnobId, MetricId};
pub use ipc::{
    Request, RequestEnvelope, Response, ResponseBody, ResponseEnvelope, Status, WatchdogStatus,
};
pub use knob::{Direction, KnobChange, KnobSpec, KnobState, Unit};
pub use plan::{
    ConsultRule, ConsultTrigger, CoreSelector, LogSource, PLAN_SCHEMA, PatternKind, Phase,
    PhaseTest, Plan, PlannedPattern, Sampling,
};
pub use telemetry::{Sample, ThermalLimit};

/// Version of the hwd IPC protocol.
pub const IPC_VERSION: u32 = 3;

/// Version of [`RISK_TEXT`]. Bump when the wording changes materially.
pub const RISK_TEXT_VERSION: u32 = 2;

/// Warning shown before enabling writes to real hardware.
pub const RISK_TEXT: &str = "Overclocking, undervolting and changing fan curves may affect your hardware warranty and cause instability, higher temperatures or silent computation errors. All risk is borne by you.";
