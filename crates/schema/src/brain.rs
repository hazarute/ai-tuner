//! Messages exchanged over the brain socket.

use serde::{Deserialize, Serialize};

use crate::goal::{Goal, TestMode};

/// Version of the brain IPC protocol.
pub const BRAIN_IPC_VERSION: u32 = 1;

/// One request line sent to the brain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrainRequestEnvelope {
    /// Protocol version, see [`BRAIN_IPC_VERSION`].
    pub v: u32,
    /// Client-chosen id echoed in the response.
    pub id: u64,
    pub req: BrainRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrainRequest {
    GetStatus,
    Start { goal: Goal, test_mode: TestMode },
    Stop,
}

/// One response line from the brain. `id` is `None` when the request could
/// not be parsed far enough to read its id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainResponseEnvelope {
    pub v: u32,
    pub id: Option<u64>,
    #[serde(flatten)]
    pub result: BrainResponseBody,
}

/// Outcome of a request, written as `{"ok":…}` or `{"err":…}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrainResponseBody {
    Ok(BrainResponse),
    Err(BrainError),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrainResponse {
    Status(BrainStatus),
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum BrainError {
    #[error("malformed request: {message}")]
    Malformed { message: String },
    #[error("protocol version mismatch, expected {expected}")]
    VersionMismatch { expected: u32 },
    #[error("internal error: {message}")]
    Internal { message: String },
}

/// Snapshot of what the brain is doing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainStatus {
    pub stage: Stage,
    pub goal: Option<Goal>,
    pub test_mode: Option<TestMode>,
    pub phase_id: Option<String>,
    pub last_explain: Option<String>,
    pub month_cost_usd: f64,
    pub cost_unknown_calls: u32,
    pub calls_today: u32,
    pub waiting: Option<WaitReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Stopped,
    Baseline,
    Planning,
    Testing,
    Consulting,
    Monitoring,
    Waiting,
}

/// Why the brain is waiting instead of working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    NoApiKey,
    /// The keyring is locked or cannot be reached, so it is not known whether
    /// it holds a key.
    KeyringUnavailable,
    NoModel,
    NoConnection,
    ProviderRefused,
    BudgetExhausted,
    CallLimit,
    NotIdle,
    IdleUnsupported,
    HwdUnavailable,
    HwdMonitorOnly,
    HwdGuardTripped,
    /// A candidate the brain did not put on the hardware is there and is
    /// left alone until it is gone.
    CandidateActive,
    /// A boost step waits until the kept value counts as stable.
    LkgSettling,
    InvalidAnswer,
    /// The model failed the qualification exam. Only a new start tries again.
    ModelNotQualified,
    /// A test run could not be carried out or observed.
    BenchFailed,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> BrainStatus {
        BrainStatus {
            stage: Stage::Waiting,
            goal: Some(Goal::CoolQuiet),
            test_mode: Some(TestMode::IdleOnly),
            phase_id: Some("p1".into()),
            last_explain: None,
            month_cost_usd: 1.5,
            cost_unknown_calls: 2,
            calls_today: 3,
            waiting: Some(WaitReason::CallLimit),
        }
    }

    #[test]
    fn brain_wire_formats() {
        let r: BrainRequest =
            serde_json::from_str(r#"{"type":"start","goal":"cool_quiet","test_mode":"idle_only"}"#)
                .unwrap();
        assert_eq!(
            r,
            BrainRequest::Start {
                goal: Goal::CoolQuiet,
                test_mode: TestMode::IdleOnly
            }
        );
        assert_eq!(
            serde_json::to_string(&BrainError::Internal {
                message: "x".into()
            })
            .unwrap(),
            r#"{"code":"internal","message":"x"}"#
        );
        assert_eq!(
            serde_json::to_string(&WaitReason::CallLimit).unwrap(),
            r#""call_limit""#
        );
        assert_eq!(
            serde_json::to_string(&WaitReason::ModelNotQualified).unwrap(),
            r#""model_not_qualified""#
        );
    }

    #[test]
    fn envelopes_wire_and_round_trip() {
        let req = BrainRequestEnvelope {
            v: BRAIN_IPC_VERSION,
            id: 4,
            req: BrainRequest::GetStatus,
        };
        let j = serde_json::to_string(&req).unwrap();
        assert_eq!(j, r#"{"v":1,"id":4,"req":{"type":"get_status"}}"#);
        assert_eq!(
            serde_json::from_str::<BrainRequestEnvelope>(&j).unwrap(),
            req
        );

        let ok = BrainResponseEnvelope {
            v: 1,
            id: Some(1),
            result: BrainResponseBody::Ok(BrainResponse::Done),
        };
        let j = serde_json::to_string(&ok).unwrap();
        assert_eq!(j, r#"{"v":1,"id":1,"ok":{"type":"done"}}"#);
        assert_eq!(
            serde_json::from_str::<BrainResponseEnvelope>(&j).unwrap(),
            ok
        );

        let err = BrainResponseEnvelope {
            v: 1,
            id: None,
            result: BrainResponseBody::Err(BrainError::VersionMismatch { expected: 1 }),
        };
        let j = serde_json::to_string(&err).unwrap();
        assert_eq!(
            j,
            r#"{"v":1,"id":null,"err":{"code":"version_mismatch","expected":1}}"#
        );
        assert_eq!(
            serde_json::from_str::<BrainResponseEnvelope>(&j).unwrap(),
            err
        );
    }

    #[test]
    fn status_and_enums_round_trip() {
        let env = BrainResponseEnvelope {
            v: 1,
            id: Some(2),
            result: BrainResponseBody::Ok(BrainResponse::Status(status())),
        };
        let j = serde_json::to_string(&env).unwrap();
        assert_eq!(
            serde_json::from_str::<BrainResponseEnvelope>(&j).unwrap(),
            env
        );
        for s in [
            Stage::Stopped,
            Stage::Baseline,
            Stage::Planning,
            Stage::Testing,
            Stage::Consulting,
            Stage::Monitoring,
            Stage::Waiting,
        ] {
            let j = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<Stage>(&j).unwrap(), s);
        }
        for w in [
            WaitReason::NoApiKey,
            WaitReason::NoModel,
            WaitReason::NoConnection,
            WaitReason::ProviderRefused,
            WaitReason::BudgetExhausted,
            WaitReason::CallLimit,
            WaitReason::NotIdle,
            WaitReason::IdleUnsupported,
            WaitReason::HwdUnavailable,
            WaitReason::HwdMonitorOnly,
            WaitReason::HwdGuardTripped,
            WaitReason::CandidateActive,
            WaitReason::LkgSettling,
            WaitReason::InvalidAnswer,
            WaitReason::BenchFailed,
        ] {
            let j = serde_json::to_string(&w).unwrap();
            assert_eq!(serde_json::from_str::<WaitReason>(&j).unwrap(), w);
        }
        for r in [BrainRequest::Stop, BrainRequest::GetStatus] {
            let j = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<BrainRequest>(&j).unwrap(), r);
        }
    }

    #[test]
    fn keyring_wait_reason_wire_name() {
        assert_eq!(
            serde_json::to_string(&WaitReason::KeyringUnavailable).unwrap(),
            r#""keyring_unavailable""#
        );
    }
}
