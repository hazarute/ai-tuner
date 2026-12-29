//! Messages exchanged over the brain socket.

use serde::{Deserialize, Serialize};

use crate::goal::{Goal, TestMode};
use crate::ids::KnobId;

/// Version of the brain IPC protocol.
pub const BRAIN_IPC_VERSION: u32 = 4;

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
    Start {
        goal: Goal,
        test_mode: TestMode,
    },
    Stop,
    /// Sets how often the model is asked again when asking leads to nothing.
    /// It is a setting of the user and outlives a session.
    SetConsultPace {
        pace: ConsultPace,
    },
    /// Tests a trial that waits for the computer to be used at once, with
    /// the verified loads, instead of waiting for use. Answered with
    /// [`BrainError::NothingToTest`] when no trial waits and nothing is held
    /// back.
    TestNow,
}

/// How the wait for the next consultation grows while consultations lead to
/// nothing. The brain turns each name into minutes, within fixed bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsultPace {
    /// Asks as often as the model wanted. While consultations lead to
    /// nothing it does not ask more often than every 15 minutes; after a
    /// trial, a refusal or an error it can ask again sooner.
    Frequent,
    /// Waits longer after each consultation in a row that led to nothing.
    #[default]
    Gradual,
    /// Waits a long time, and longer still after each consultation in a row
    /// that led to nothing.
    Rare,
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
    Status(Box<BrainStatus>),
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
    /// `test_now` was asked while no trial waits for use.
    #[error("nothing waits to be tested")]
    NothingToTest,
}

/// The language of what the user reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    #[default]
    En,
    Tr,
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
    /// What the brain is set to write its texts for the user in. English for a
    /// brain that does not say so.
    #[serde(default)]
    pub language: Language,
    /// How the wait for the next consultation grows while consultations lead
    /// to nothing.
    #[serde(default)]
    pub consult_pace: ConsultPace,
    /// A trial waits for the computer to be used: its candidate is on the
    /// hardware, or it was put off and is to be tried again. Whatever the
    /// reason shown in `waiting`; `test_now` is taken up where this or
    /// `loads_held` says that there is something to test.
    #[serde(default)]
    pub trial_waits: bool,
    /// A test the user asked for runs (or ran) without the computer being
    /// kept awake, because the request for that got no answer: it may sleep
    /// during the loads.
    #[serde(default)]
    pub awake_lock_missing: bool,
    /// The brain can tell when the user is away (an idle gate is present).
    /// Whether the waiting trial itself will be tested while idle is reported
    /// by `idle_test_for_trial`.
    #[serde(default)]
    pub idle_test_possible: bool,
    /// The brain can actually start an automatic idle test for the waiting
    /// trial right now (an idle gate is present, per-core use is measurable,
    /// the remaining need is only Curve Optimizer cores, and neither a pending
    /// consultation nor a model block holds the trial back).
    #[serde(default)]
    pub idle_test_for_trial: bool,
    /// The waiting trial is not tested while idle right now only because an
    /// idle test of it ended without a verdict (a sleep, a cut run) since the
    /// user was last seen: it is tested by itself again once the user has
    /// been back at the computer and leaves it.
    #[serde(default)]
    pub idle_test_after_return: bool,
    /// Limit trials are stopped until the user starts again because they
    /// failed repeatedly or one failed at the CPU's factory voltage
    /// settings.
    #[serde(default)]
    pub limit_trials_stopped: bool,
    /// Knobs of the current phase, or of a trial that waits, that are not
    /// currently offered by the daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_knobs: Vec<KnobId>,
    /// That a limit trial waits and what runs it, in the user's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_trial_wait: Option<String>,
    /// That values, the re-test of what is kept or the first measurement of the
    /// computer are held back over what their loads did, although no trial
    /// waits, and what releases them, in the user's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loads_held: Option<String>,
    /// That a paid call to the model could not be stored, so that the model is
    /// not asked again until storing works, in the user's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_trouble: Option<String>,
    /// What keeps trials from being carried out, where that goes on, in the
    /// user's language. A limit trial that waits has `limit_trial_wait`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_trouble: Option<String>,
    /// That the computer crashed while tuning was stopped and what became of
    /// the kept values, in the user's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_crash: Option<String>,
    /// What the model said about its last decision, where `last_explain` says
    /// why limit trials are stopped instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_explain: Option<String>,
    /// Which loads the kept curve-optimizer values passed, from the program's
    /// own record and not from what the model says, in the user's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_loads: Option<String>,
    /// What the kept curve-optimizer values changed in speed, power and
    /// temperature, as the program measured it, in the user's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_gain: Option<String>,
    /// Where that measurement stands. Absent while no such value is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain_measurement: Option<GainMeasurement>,
    /// How long the tests of the trial take that is under way, or that waits
    /// for the user to be away, where its finished tests count over the
    /// user's returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_minutes: Option<TrialMinutes>,
}

/// The loads that a trial is tested with, in minutes. What is measured of the
/// speed for a limit trial comes on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialMinutes {
    pub planned: u32,
    /// Those of them that are finished, also in earlier absences.
    pub finished: u32,
}

/// Where the measurement of what the kept curve-optimizer values gain stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GainMeasurement {
    pub state: GainStage,
    /// While it is put off: the Unix time in milliseconds before which it does
    /// not begin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before_ms: Option<u64>,
    /// What it waits for, or why it is put off or not made: a sentence in the
    /// user's language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GainStage {
    /// It begins as soon as the user is away.
    Due,
    /// Something else comes first. When it begins cannot be told.
    Waits,
    Running,
    PutOff,
    /// It is not made for these values.
    NotMeasured,
    Measured,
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
    /// The model is asked again only when the computer has been used, and it
    /// has not been used enough since the last time.
    NotEnoughUse,
    /// A candidate waits on the hardware, or a deferred one waits to be
    /// tried again, for the computer to be used: a trial in normal use
    /// passes only with enough use.
    TrialNeedsUse,
    /// A knob of the current phase is not currently offered by the hardware
    /// daemon.
    KnobNotOffered,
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
            consult_pace: ConsultPace::Rare,
            trial_waits: false,
            awake_lock_missing: false,
            idle_test_possible: false,
            idle_test_for_trial: false,
            idle_test_after_return: false,
            limit_trials_stopped: false,
            missing_knobs: Vec::new(),
            limit_trial_wait: None,
            loads_held: None,
            history_trouble: None,
            trial_trouble: None,
            stopped_crash: None,
            language: Default::default(),
            model_explain: None,
            kept_loads: None,
            kept_gain: None,
            gain_measurement: None,
            trial_minutes: None,
        }
    }

    #[test]
    fn the_gain_measurement_is_absent_where_nothing_is_said_of_it() {
        let mut value = serde_json::to_value(status()).unwrap();
        assert!(value.get("gain_measurement").is_none());
        value["gain_measurement"] =
            serde_json::json!({"state": "put_off", "not_before_ms": 5, "reason": "r"});
        let read: BrainStatus = serde_json::from_value(value).unwrap();
        let told = GainMeasurement {
            state: GainStage::PutOff,
            not_before_ms: Some(5),
            reason: Some("r".into()),
        };
        assert_eq!(read.gain_measurement, Some(told));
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
        assert_eq!(j, r#"{"v":4,"id":4,"req":{"type":"get_status"}}"#);
        assert_eq!(
            serde_json::from_str::<BrainRequestEnvelope>(&j).unwrap(),
            req
        );

        let ok = BrainResponseEnvelope {
            v: 4,
            id: Some(1),
            result: BrainResponseBody::Ok(BrainResponse::Done),
        };
        let j = serde_json::to_string(&ok).unwrap();
        assert_eq!(j, r#"{"v":4,"id":1,"ok":{"type":"done"}}"#);
        assert_eq!(
            serde_json::from_str::<BrainResponseEnvelope>(&j).unwrap(),
            ok
        );

        let err = BrainResponseEnvelope {
            v: 4,
            id: None,
            result: BrainResponseBody::Err(BrainError::VersionMismatch { expected: 4 }),
        };
        let j = serde_json::to_string(&err).unwrap();
        assert_eq!(
            j,
            r#"{"v":4,"id":null,"err":{"code":"version_mismatch","expected":4}}"#
        );
        assert_eq!(
            serde_json::from_str::<BrainResponseEnvelope>(&j).unwrap(),
            err
        );
    }

    #[test]
    fn the_protocol_version_went_up_with_the_test_now_request() {
        assert_eq!(BRAIN_IPC_VERSION, 4);
        assert_eq!(
            serde_json::to_string(&BrainRequest::TestNow).unwrap(),
            r#"{"type":"test_now"}"#
        );
        assert_eq!(
            serde_json::to_string(&WaitReason::NotEnoughUse).unwrap(),
            r#""not_enough_use""#
        );
    }

    #[test]
    fn asking_to_test_with_nothing_waiting_has_its_own_error() {
        let error = BrainError::NothingToTest;
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"code":"nothing_to_test"}"#
        );
        assert_eq!(error.to_string(), "nothing waits to be tested");
    }

    #[test]
    fn a_status_from_before_trials_waited_says_none_does() {
        let mut value = serde_json::to_value(status()).unwrap();
        assert!(
            value
                .as_object_mut()
                .unwrap()
                .remove("trial_waits")
                .is_some()
        );
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(!older.trial_waits);
        let mut value = serde_json::to_value(status()).unwrap();
        assert!(
            value
                .as_object_mut()
                .unwrap()
                .remove("awake_lock_missing")
                .is_some()
        );
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(!older.awake_lock_missing);
    }

    #[test]
    fn a_status_from_before_the_idle_test_says_none_is_possible() {
        let mut value = serde_json::to_value(status()).unwrap();
        assert!(
            value
                .as_object_mut()
                .unwrap()
                .remove("idle_test_possible")
                .is_some()
        );
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(!older.idle_test_possible);
    }

    #[test]
    fn old_status_without_idle_test_for_trial_reads_false() {
        let mut value = serde_json::to_value(status()).unwrap();
        let obj = value.as_object_mut().unwrap();
        assert!(obj.remove("idle_test_possible").is_some());
        assert!(obj.remove("idle_test_for_trial").is_some());
        let without_both: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(!without_both.idle_test_possible);
        assert!(!without_both.idle_test_for_trial);

        let mut value = serde_json::to_value(status()).unwrap();
        let obj = value.as_object_mut().unwrap();
        obj.insert("idle_test_possible".into(), serde_json::Value::Bool(true));
        assert!(obj.remove("idle_test_for_trial").is_some());
        let gate_only: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(gate_only.idle_test_possible);
        assert!(!gate_only.idle_test_for_trial);
    }

    #[test]
    fn old_status_without_idle_test_after_return_reads_false() {
        let mut value = serde_json::to_value(BrainStatus {
            idle_test_after_return: true,
            ..status()
        })
        .unwrap();
        let obj = value.as_object_mut().unwrap();
        assert!(obj.remove("idle_test_after_return").is_some());
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(!older.idle_test_after_return);
    }

    #[test]
    fn the_wait_for_a_trial_that_needs_use_has_its_own_name() {
        assert_eq!(
            serde_json::to_string(&WaitReason::TrialNeedsUse).unwrap(),
            r#""trial_needs_use""#
        );
    }

    #[test]
    fn status_and_enums_round_trip() {
        let env = BrainResponseEnvelope {
            v: 4,
            id: Some(2),
            result: BrainResponseBody::Ok(BrainResponse::Status(Box::new(status()))),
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
            WaitReason::NotEnoughUse,
            WaitReason::TrialNeedsUse,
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
        for r in [
            BrainRequest::Stop,
            BrainRequest::GetStatus,
            BrainRequest::TestNow,
            BrainRequest::SetConsultPace {
                pace: ConsultPace::Frequent,
            },
        ] {
            let j = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<BrainRequest>(&j).unwrap(), r);
        }
    }

    #[test]
    fn consult_pace_wire_names_and_default() {
        for (pace, name) in [
            (ConsultPace::Frequent, "frequent"),
            (ConsultPace::Gradual, "gradual"),
            (ConsultPace::Rare, "rare"),
        ] {
            assert_eq!(serde_json::to_string(&pace).unwrap(), format!("\"{name}\""));
            let request = format!(r#"{{"type":"set_consult_pace","pace":"{name}"}}"#);
            assert_eq!(
                serde_json::from_str::<BrainRequest>(&request).unwrap(),
                BrainRequest::SetConsultPace { pace }
            );
        }
        assert_eq!(ConsultPace::default(), ConsultPace::Gradual);
        assert!(
            serde_json::from_str::<BrainRequest>(r#"{"type":"set_consult_pace","pace":"minutes"}"#)
                .is_err()
        );
        // A status without the field (an older brain) reads as the default.
        let mut value = serde_json::to_value(status()).unwrap();
        value.as_object_mut().unwrap().remove("consult_pace");
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert_eq!(older.consult_pace, ConsultPace::Gradual);
    }

    #[test]
    fn keyring_wait_reason_wire_name() {
        assert_eq!(
            serde_json::to_string(&WaitReason::KeyringUnavailable).unwrap(),
            r#""keyring_unavailable""#
        );
    }

    #[test]
    fn old_status_without_limit_trials_stopped_reads_false() {
        let mut value = serde_json::to_value(BrainStatus {
            limit_trials_stopped: true,
            ..status()
        })
        .unwrap();
        let obj = value.as_object_mut().unwrap();
        assert!(obj.remove("limit_trials_stopped").is_some());
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(!older.limit_trials_stopped);
    }

    #[test]
    fn a_status_that_names_no_language_is_english() {
        let mut value = serde_json::to_value(BrainStatus {
            language: Language::Tr,
            ..status()
        })
        .unwrap();
        let obj = value.as_object_mut().unwrap();
        assert_eq!(obj.remove("language"), Some("tr".into()));
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert_eq!(older.language, Language::En);
    }

    #[test]
    fn a_status_from_before_loads_were_held_says_none_is() {
        let held = BrainStatus {
            loads_held: Some("held".into()),
            ..status()
        };
        let mut value = serde_json::to_value(held).unwrap();
        let removed = value.as_object_mut().unwrap().remove("loads_held");
        assert_eq!(removed, Some("held".into()));
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert_eq!(older, status());
        // Nothing new is sent where nothing is held.
        assert!(!serde_json::to_string(&older).unwrap().contains("held"));
    }

    #[test]
    fn old_status_without_missing_knobs_reads_empty() {
        let mut value = serde_json::to_value(BrainStatus {
            missing_knobs: vec![KnobId::try_from("cpu.co.core0").unwrap()],
            limit_trial_wait: None,
            ..status()
        })
        .unwrap();
        let obj = value.as_object_mut().unwrap();
        assert!(obj.remove("missing_knobs").is_some());
        let older: BrainStatus = serde_json::from_value(value).unwrap();
        assert!(older.missing_knobs.is_empty());
    }
}
