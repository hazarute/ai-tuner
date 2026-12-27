//! Errors returned over the hwd socket.

use serde::{Deserialize, Serialize};

use crate::ids::KnobId;

/// Why a requested knob value was refused. Values are never clamped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Rejection {
    /// Value lies outside the knob's effective safe range.
    OutOfSafeRange { min: i32, max: i32 },
    /// Knob never allows values above its factory setting in any goal.
    NeverAboveFactory { factory: i32 },
    /// Value is above factory and the current goal is not
    /// `highest_performance`.
    GoalForbidsAboveFactory { factory: i32 },
    /// Value is not a multiple of the knob step.
    NotStepMultiple { step: i32 },
    /// Change away from stability from the current value exceeds the per-change limit.
    DeltaTooLarge { max: i32 },
    /// Value above factory is more than one step above the last kept value.
    StepNotProven { lkg: i32, max: i32 },
    /// A non-factory LKG has not yet been marked stable.
    LkgNotStable,
    /// Value leaves less than the required margin from a known failure point.
    MarginTooSmall {
        failed_at: i32,
        min_margin_steps: u32,
    },
    /// Between two points of a fan curve the fan would run slower than its
    /// temperature floor, and slower than the factory curve does there.
    SlowsCurveBelowFloor { temp_c: i32, pwm: i32, min_pwm: i32 },
}

/// Error answer to a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ApiError {
    #[error("unknown knob {knob}")]
    UnknownKnob { knob: KnobId },
    #[error("knob {knob} appears more than once in the change")]
    DuplicateKnob { knob: KnobId },
    #[error("knob {knob} rejected: {rejection:?}")]
    KnobRejected { knob: KnobId, rejection: Rejection },
    #[error("no goal has been set")]
    NoGoal,
    #[error("tuning is stopped")]
    Stopped,
    #[error("daemon is in monitor-only mode")]
    MonitorOnly,
    #[error("boot loop guard is tripped")]
    GuardTripped,
    #[error("boot loop guard is not tripped")]
    GuardNotTripped,
    #[error("change list is empty")]
    EmptyChange,
    #[error("knob state changed before the candidate could be applied")]
    StateChanged,
    #[error("no candidate is active")]
    NoCandidate,
    #[error("knob {knob} read back {read} after writing {wrote}")]
    ReadbackMismatch { knob: KnobId, wrote: i32, read: i32 },
    #[error("hardware error: {message}")]
    Hardware {
        message: String,
        /// In the answer to an apply: whether writing had begun when it
        /// failed. `None` in any other answer, and from a daemon that does
        /// not tell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wrote: Option<bool>,
    },
    #[error("malformed request: {message}")]
    Malformed { message: String },
    #[error("protocol version mismatch, expected {expected}")]
    VersionMismatch { expected: u32 },
    #[error("request line longer than {max_bytes} bytes")]
    LineTooLong { max_bytes: usize },
    #[error("platform error: {message}")]
    Platform { message: String },
    #[error("the computer is asleep")]
    Sleeping,
    #[error("risk consent required before writing to real hardware")]
    ConsentRequired,
}

impl ApiError {
    /// A hardware error that says nothing of a write.
    pub fn hardware(message: impl Into<String>) -> Self {
        Self::Hardware {
            message: message.into(),
            wrote: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a daemon that does not tell sent, and what a client that does not
    /// know the field reads.
    #[test]
    fn whether_an_apply_wrote_is_left_out_where_it_is_not_known() {
        let old = r#"{"code":"hardware","message":"m"}"#;
        let error: ApiError = serde_json::from_str(old).unwrap();
        assert_eq!(error, ApiError::hardware("m"));
        assert_eq!(serde_json::to_string(&error).unwrap(), old);

        #[derive(Deserialize)]
        #[serde(tag = "code", rename_all = "snake_case")]
        enum Before {
            Hardware { message: String },
        }
        let told = serde_json::to_string(&ApiError::Hardware {
            message: "m".into(),
            wrote: Some(true),
        });
        let Before::Hardware { message } = serde_json::from_str(&told.unwrap()).unwrap();
        assert_eq!(message, "m");
    }
}
