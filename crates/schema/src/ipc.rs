//! Request and response messages exchanged over the hwd socket.

use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::event::Event;
use crate::goal::Goal;
use crate::knob::{GuardKnob, KnobChange, KnobState};
use crate::telemetry::Sample;

/// One request line sent by a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    /// Protocol version, see [`crate::IPC_VERSION`].
    pub v: u32,
    /// Client-chosen id echoed in the response.
    pub id: u64,
    pub req: Request,
}

/// Operation requested from hwd.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello,
    GetStatus,
    ListKnobs,
    ReadTelemetry,
    SetGoal {
        goal: Goal,
    },
    SetGoalIfNoCandidate {
        goal: Goal,
    },
    /// Sets the goal only if there is no newer factory reset.
    SetGoalIfResetUnchanged {
        goal: Goal,
        factory_reset_id: String,
    },
    ApplyCandidate {
        changes: Vec<KnobChange>,
    },
    ApplyCandidateIfUnchanged {
        changes: Vec<KnobChange>,
        expected: Vec<GuardKnob>,
    },
    ReserveCandidate,
    ApplyOwnedCandidateIfUnchanged {
        candidate_id: String,
        changes: Vec<KnobChange>,
        expected: Vec<GuardKnob>,
    },
    PromoteOwnedCandidate {
        candidate_id: String,
    },
    RevertOwnedCandidate {
        candidate_id: String,
    },
    MarkOwnedCandidateFailed {
        candidate_id: String,
        note: String,
    },
    PromoteCandidate,
    RevertToLkg,
    MarkCandidateFailed {
        note: String,
    },
    FactoryReset,
    AcknowledgeGuard,
    Heartbeat,
    GetEvents {
        since_seq: u64,
    },
    GetWatchdog,
    SetWatchdog {
        enabled: bool,
    },
    AcceptRisk {
        text_version: u32,
    },
}

/// One response line sent by hwd. `id` is `None` when the request could not
/// be parsed far enough to read its id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    pub v: u32,
    pub id: Option<u64>,
    #[serde(flatten)]
    pub result: ResponseBody,
}

/// Outcome of a request, written as `{"ok":…}` or `{"err":…}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseBody {
    Ok(Response),
    Err(ApiError),
}

/// Successful answer to a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        version: u32,
        daemon_version: String,
    },
    Status(Status),
    Knobs {
        knobs: Vec<KnobState>,
    },
    Telemetry {
        samples: Vec<Sample>,
    },
    Events {
        events: Vec<Event>,
    },
    Watchdog(WatchdogStatus),
    CandidateReserved {
        candidate_id: String,
    },
    Done,
}

/// State of the hardware watchdog timer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogStatus {
    pub available: bool,
    /// Kernel module name, for example `sp5100_tco`.
    pub driver: Option<String>,
    pub running_now: bool,
    pub enabled: bool,
    pub nowayout: bool,
    pub change_needs_reboot: bool,
}

/// Daemon state reported by `get_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub goal: Option<Goal>,
    pub monitor_only: bool,
    pub guard_tripped: bool,
    pub stopped: bool,
    /// Changes at each factory reset, including when tuning stays stopped.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub factory_reset_id: String,
    pub candidate_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    pub hardware_id: String,
    pub last_event_seq: u64,
    /// Changes at each start of the daemon that found no mark of an orderly
    /// shutdown, also where the event log tells nothing of it: hwd wrote
    /// nothing then, so it speaks against no value. `None` from a daemon that
    /// does not tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unclean_start_id: Option<String>,
    #[serde(default = "default_real_hardware")]
    pub real_hardware: bool,
    #[serde(default)]
    pub lkg_stable_in_s: Option<u64>,
    /// The kept values are not on the hardware yet after a start or a wake-up:
    /// writing them is tried again shortly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept_values_pending: bool,
}

fn default_real_hardware() -> bool {
    true
}

#[cfg(test)]
mod tests {
    /// Messages as an earlier version wrote them.
    #[test]
    fn messages_with_the_former_name_of_a_goal_are_read() {
        use super::{Request, RequestEnvelope, Response, ResponseBody, ResponseEnvelope};
        let goal = crate::Goal::HighestPerformance;

        for (request, expected) in [
            (
                r#"{"type":"set_goal","goal":"push_limits"}"#,
                Request::SetGoal { goal },
            ),
            (
                r#"{"type":"set_goal_if_no_candidate","goal":"push_limits"}"#,
                Request::SetGoalIfNoCandidate { goal },
            ),
            (
                r#"{"type":"set_goal_if_reset_unchanged","goal":"push_limits","factory_reset_id":"r"}"#,
                Request::SetGoalIfResetUnchanged {
                    goal,
                    factory_reset_id: "r".into(),
                },
            ),
        ] {
            let line = format!(r#"{{"v":1,"id":2,"req":{request}}}"#);
            let envelope: RequestEnvelope = serde_json::from_str(&line).expect(request);
            assert_eq!(envelope.req, expected);
        }

        let status = r#"{"v":1,"id":2,"ok":{"type":"status","goal":"push_limits","monitor_only":false,"guard_tripped":false,"stopped":false,"candidate_active":false,"hardware_id":"old","last_event_seq":0}}"#;
        let envelope: ResponseEnvelope = serde_json::from_str(status).expect("status");
        let ResponseBody::Ok(Response::Status(status)) = envelope.result else {
            panic!("{envelope:?}");
        };
        assert_eq!(status.goal, Some(goal));

        let knobs = r#"{"v":1,"id":2,"ok":{"type":"knobs","knobs":[{"spec":{"id":"cpu.boost_limit_mhz","unit":"mhz","step":25,"hw_min":0,"hw_max":6000,"safe_min":0,"safe_max":6000,"max_delta_per_change":25,"stable_direction":"decrease","min_margin_steps":1,"above_factory_requires_push_limits":true,"readback":true},"factory":5000,"lkg":5000,"current":5000,"effective_min":0,"effective_max":6000}]}}"#;
        let envelope: ResponseEnvelope = serde_json::from_str(knobs).expect("knobs");
        let ResponseBody::Ok(Response::Knobs { knobs }) = envelope.result else {
            panic!("{envelope:?}");
        };
        assert!(knobs[0].spec.above_factory_requires_highest_performance);
    }

    #[test]
    fn status_old_json_defaults_safely() {
        let status: super::Status = serde_json::from_str(
            r#"{"goal":null,"monitor_only":true,"guard_tripped":false,"stopped":false,"candidate_active":false,"hardware_id":"old","last_event_seq":0}"#,
        ).unwrap();
        assert!(status.real_hardware);
        assert_eq!(status.lkg_stable_in_s, None);
        assert_eq!(status.unclean_start_id, None);
        assert!(!status.kept_values_pending);
    }

    /// A field of a newer daemon is passed over, unlike an event of a kind
    /// that is not known, which makes the whole answer unreadable.
    #[test]
    fn a_status_with_more_fields_is_read_and_an_unknown_event_is_not() {
        let answer = |body: &str| format!(r#"{{"v":3,"id":1,"ok":{body}}}"#);
        let status = answer(
            r#"{"type":"status","goal":null,"monitor_only":true,"guard_tripped":false,"stopped":false,"candidate_active":false,"hardware_id":"new","last_event_seq":0,"told_by_a_newer_one":"id"}"#,
        );
        assert!(serde_json::from_str::<super::ResponseEnvelope>(&status).is_ok());
        let event = answer(
            r#"{"type":"events","events":[{"seq":1,"at_unix_ms":2,"type":"told_by_a_newer_one"}]}"#,
        );
        assert!(serde_json::from_str::<super::ResponseEnvelope>(&event).is_err());
    }
    use std::collections::BTreeMap;

    use super::*;
    use crate::error::{ApiError, Rejection};
    use crate::event::{Event, EventKind, RevertReason};
    use crate::goal::Goal;
    use crate::knob::KnobChange;

    #[test]
    fn request_wire() {
        let e: RequestEnvelope = serde_json::from_str(
            r#"{"v":1,"id":7,"req":{"type":"apply_candidate","changes":[{"knob":"cpu.co.core3","value":-20}]}}"#,
        )
        .unwrap();
        assert_eq!(e.id, 7);
        assert!(
            matches!(e.req, Request::ApplyCandidate { ref changes } if changes[0].value == -20)
        );
    }

    #[test]
    fn error_wire() {
        let r = ResponseEnvelope {
            v: 1,
            id: Some(7),
            result: ResponseBody::Err(ApiError::KnobRejected {
                knob: "cpu.co.core3".parse().unwrap(),
                rejection: Rejection::DeltaTooLarge { max: 5 },
            }),
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"v":1,"id":7,"err":{"code":"knob_rejected","knob":"cpu.co.core3","rejection":{"reason":"delta_too_large","max":5}}}"#
        );
    }

    #[test]
    fn ok_wire() {
        let r = ResponseEnvelope {
            v: 1,
            id: Some(1),
            result: ResponseBody::Ok(Response::Done),
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"v":1,"id":1,"ok":{"type":"done"}}"#
        );
    }

    #[test]
    fn event_wire_and_consult() {
        let ev = Event {
            seq: 3,
            at_unix_ms: 0,
            candidate_id: None,
            kind: EventKind::CandidateReverted {
                reason: RevertReason::Thermal,
            },
        };
        assert_eq!(
            serde_json::to_string(&ev).unwrap(),
            r#"{"seq":3,"at_unix_ms":0,"type":"candidate_reverted","reason":"thermal"}"#
        );
        assert!(!EventKind::HeartbeatLost.is_mandatory_consult());
        assert!(
            !EventKind::StateForOtherHardware {
                file: "failures.json".into(),
            }
            .is_mandatory_consult()
        );
        assert!(EventKind::BootLoopGuardTripped.is_mandatory_consult());
    }

    fn round_trip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).unwrap();
        let back: T =
            serde_json::from_str(&json).unwrap_or_else(|e| panic!("cannot parse back {json}: {e}"));
        assert_eq!(&back, value, "round trip changed {json}");
    }

    fn sample_watchdog() -> WatchdogStatus {
        WatchdogStatus {
            available: true,
            driver: Some("sp5100_tco".into()),
            running_now: false,
            enabled: false,
            nowayout: false,
            change_needs_reboot: false,
        }
    }

    #[test]
    fn watchdog_and_sleep_wire() {
        use crate::event::{KernelError, KernelErrorKind};
        let ev = EventKind::KernelErrorsInPreviousBoot {
            mce: 1,
            nvidia_xid: 0,
            samples: vec!["x".into()],
        };
        assert_eq!(
            serde_json::to_string(&ev).unwrap(),
            r#"{"type":"kernel_errors_in_previous_boot","mce":1,"nvidia_xid":0,"samples":["x"]}"#
        );
        assert!(ev.is_mandatory_consult());
        assert_eq!(
            serde_json::to_string(&Request::SetWatchdog { enabled: true }).unwrap(),
            r#"{"type":"set_watchdog","enabled":true}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::Watchdog(sample_watchdog())).unwrap(),
            r#"{"type":"watchdog","available":true,"driver":"sp5100_tco","running_now":false,"enabled":false,"nowayout":false,"change_needs_reboot":false}"#
        );
        assert_eq!(
            serde_json::to_string(&RevertReason::Sleep).unwrap(),
            r#""sleep""#
        );
        assert_eq!(
            serde_json::to_string(&ApiError::Sleeping).unwrap(),
            r#"{"code":"sleeping"}"#
        );
        assert_eq!(
            serde_json::to_string(&KernelErrorKind::NvidiaXid { xid: Some(79) }).unwrap(),
            r#"{"kind":"nvidia_xid","xid":79}"#
        );
        for kind in [
            KernelErrorKind::Mce,
            KernelErrorKind::NvidiaXid { xid: None },
            KernelErrorKind::NvidiaXid { xid: Some(79) },
        ] {
            round_trip(&kind);
            round_trip(&KernelError {
                kind,
                at_unix_ms: 5,
                line: "l".into(),
                cpu: Some(3),
            });
        }
    }

    fn all_requests() -> Vec<Request> {
        vec![
            Request::Hello,
            Request::GetStatus,
            Request::ListKnobs,
            Request::ReadTelemetry,
            Request::SetGoal {
                goal: Goal::HighestPerformance,
            },
            Request::SetGoalIfNoCandidate {
                goal: Goal::HighestPerformance,
            },
            Request::SetGoalIfResetUnchanged {
                goal: Goal::HighestPerformance,
                factory_reset_id: "reset".into(),
            },
            Request::ReserveCandidate,
            Request::ApplyOwnedCandidateIfUnchanged {
                candidate_id: "candidate".into(),
                changes: Vec::new(),
                expected: Vec::new(),
            },
            Request::ApplyCandidate {
                changes: vec![KnobChange {
                    knob: "cpu.co.core3".parse().unwrap(),
                    value: -20,
                }],
            },
            Request::PromoteCandidate,
            Request::RevertToLkg,
            Request::MarkCandidateFailed {
                note: "froze in game".into(),
            },
            Request::FactoryReset,
            Request::AcknowledgeGuard,
            Request::Heartbeat,
            Request::GetEvents { since_seq: 42 },
            Request::GetWatchdog,
            Request::SetWatchdog { enabled: true },
            Request::AcceptRisk {
                text_version: crate::RISK_TEXT_VERSION,
            },
        ]
    }

    fn all_event_kinds() -> Vec<EventKind> {
        let knob: crate::ids::KnobId = "cpu.co.core3".parse().unwrap();
        let values: BTreeMap<_, _> = [(knob.clone(), -20)].into_iter().collect();
        vec![
            EventKind::CandidateApplied {
                values: values.clone(),
            },
            EventKind::CandidatePromoted {
                values: values.clone(),
            },
            EventKind::CandidateReverted {
                reason: RevertReason::Requested,
            },
            EventKind::CandidateReverted {
                reason: RevertReason::MarkedFailed,
            },
            EventKind::CandidateReverted {
                reason: RevertReason::Thermal,
            },
            EventKind::CandidateReverted {
                reason: RevertReason::HeartbeatLost,
            },
            EventKind::CandidateReverted {
                reason: RevertReason::ReadbackMismatch,
            },
            EventKind::CandidateReverted {
                reason: RevertReason::HardwareError,
            },
            EventKind::CandidateReverted {
                reason: RevertReason::Shutdown,
            },
            EventKind::CandidateReverted {
                reason: RevertReason::Sleep,
            },
            EventKind::KernelErrorsInPreviousBoot {
                mce: 1,
                nvidia_xid: 0,
                samples: vec!["x".into()],
            },
            EventKind::CandidateCrashed { values },
            EventKind::CandidateDiscardedOnShutdown,
            EventKind::ReadbackMismatch {
                knob: knob.clone(),
                wrote: -20,
                read: -15,
            },
            EventKind::RevertFailed {
                message: "write failed".into(),
            },
            EventKind::ThermalTrip {
                metric: "cpu.tctl".parse().unwrap(),
                value_c: 96.5,
                limit_c: 95.0,
                cooling: Default::default(),
            },
            EventKind::HeartbeatLost,
            EventKind::FactoryReset,
            EventKind::GoalChanged {
                from: None,
                to: Goal::CoolQuiet,
            },
            EventKind::GoalChanged {
                from: Some(Goal::HighestPerformance),
                to: Goal::CoolPerformance,
            },
            EventKind::LimitsSnappedToFactory {
                knobs: vec![knob.clone()],
            },
            EventKind::BootLoopGuardTripped,
            EventKind::GuardAcknowledged,
            EventKind::HardwareChanged {
                expected: "a".into(),
                found: "b".into(),
            },
            EventKind::StateCorrupt {
                file: "lkg.json".into(),
            },
            EventKind::StateForOtherHardware {
                file: "failures.json".into(),
            },
            EventKind::ChangeRejected {
                error: ApiError::KnobRejected {
                    knob: knob.clone(),
                    rejection: Rejection::MarginTooSmall {
                        failed_at: -30,
                        min_margin_steps: 3,
                    },
                },
            },
            EventKind::ChangeRejected {
                error: ApiError::KnobRejected {
                    knob: knob.clone(),
                    rejection: Rejection::SlowsCurveBelowFloor {
                        temp_c: 51,
                        pwm: 56,
                        min_pwm: 65,
                    },
                },
            },
            EventKind::FactoryOutOfRange {
                knob: knob.clone(),
                factory: -45,
                min: -40,
                max: 10,
            },
            EventKind::LkgOutOfRange {
                knob: knob.clone(),
                lkg: -45,
            },
            EventKind::RestartNeeded {
                reason: "factory unknown after a write this boot".into(),
            },
            EventKind::BiosLimitLowered {
                knob: knob.clone(),
                factory: 1000,
                now: 200,
            },
            EventKind::SavedValuesNotOffered { knobs: vec![knob] },
        ]
    }

    #[test]
    fn protocol_version_is_three() {
        // Requests, event kinds and rejections were added since version 1.
        assert_eq!(crate::IPC_VERSION, 3);
    }

    #[test]
    fn every_type_round_trips() {
        for (i, req) in all_requests().into_iter().enumerate() {
            round_trip(&RequestEnvelope {
                v: crate::IPC_VERSION,
                id: i as u64,
                req,
            });
        }
        for (i, kind) in all_event_kinds().into_iter().enumerate() {
            round_trip(&kind);
            round_trip(&Event {
                seq: i as u64,
                at_unix_ms: 1_700_000_000_000,
                candidate_id: Some("candidate".into()),
                kind,
            });
        }
        let bodies = [
            ResponseBody::Ok(Response::Hello {
                version: crate::IPC_VERSION,
                daemon_version: "0.1.0".into(),
            }),
            ResponseBody::Ok(Response::Status(Status {
                goal: Some(Goal::CoolQuiet),
                monitor_only: false,
                guard_tripped: true,
                stopped: false,
                factory_reset_id: "reset".into(),
                candidate_active: true,
                candidate_id: Some("candidate".into()),
                hardware_id: "hw".into(),
                last_event_seq: u64::MAX,
                unclean_start_id: Some("start".into()),
                real_hardware: true,
                lkg_stable_in_s: Some(23),
                kept_values_pending: true,
            })),
            ResponseBody::Ok(Response::Knobs { knobs: vec![] }),
            ResponseBody::Ok(Response::Telemetry {
                samples: vec![crate::telemetry::Sample {
                    metric: "cpu.tctl".parse().unwrap(),
                    value: 61.25,
                }],
            }),
            ResponseBody::Ok(Response::Events {
                events: vec![Event {
                    seq: 9,
                    at_unix_ms: 5,
                    candidate_id: None,
                    kind: EventKind::HeartbeatLost,
                }],
            }),
            ResponseBody::Ok(Response::Watchdog(sample_watchdog())),
            ResponseBody::Ok(Response::CandidateReserved {
                candidate_id: "candidate".into(),
            }),
            ResponseBody::Ok(Response::Done),
            ResponseBody::Err(ApiError::NoGoal),
            ResponseBody::Err(ApiError::Sleeping),
            ResponseBody::Err(ApiError::Platform {
                message: "m".into(),
            }),
            ResponseBody::Err(ApiError::LineTooLong { max_bytes: 65536 }),
            ResponseBody::Err(ApiError::ConsentRequired),
        ];
        for id in [Some(1), None] {
            for result in bodies.iter().cloned() {
                round_trip(&ResponseEnvelope { v: 1, id, result });
            }
        }
    }

    #[test]
    fn accept_risk_wire_format() {
        assert_eq!(crate::RISK_TEXT_VERSION, 2);
        assert!(!crate::RISK_TEXT.is_empty());
        let text_lower = crate::RISK_TEXT.to_ascii_lowercase();
        assert!(text_lower.contains("warranty"));
        assert!(text_lower.contains("risk"));
        assert!(text_lower.contains("silent"));
        // The wording covers fan curves, and the version moved with it so
        // that consent given to the older text is asked for again.
        assert!(text_lower.contains("fan"));
        assert_eq!(
            crate::RISK_TEXT,
            "Overclocking, undervolting and changing fan curves may affect your hardware warranty and cause instability, higher temperatures or silent computation errors. All risk is borne by you."
        );

        let req = Request::AcceptRisk {
            text_version: crate::RISK_TEXT_VERSION,
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"type":"accept_risk","text_version":2}"#
        );
        let env: RequestEnvelope =
            serde_json::from_str(r#"{"v":2,"id":9,"req":{"type":"accept_risk","text_version":2}}"#)
                .unwrap();
        assert_eq!(env.id, 9);
        assert_eq!(env.req, req);

        assert_eq!(
            serde_json::to_string(&ApiError::ConsentRequired).unwrap(),
            r#"{"code":"consent_required"}"#
        );
    }
}
