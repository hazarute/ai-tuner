//! Parsing of plan and decision answers from model text.

use aituner_schema::{DECISION_SCHEMA, Decision, PLAN_SCHEMA, Plan};
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

use crate::extract::{MAX_ANSWER_BYTES, Scan, scan};

/// Why a model answer could not be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AnswerError {
    #[error("no JSON object found in the answer")]
    NoJson,
    #[error("wrong schema: expected `{expected}`")]
    WrongSchema {
        expected: &'static str,
        found: Option<String>,
    },
    #[error("missing required field `{field}`")]
    MissingField { field: String },
    #[error("invalid answer: {message}")]
    Invalid { message: String },
}

impl AnswerError {
    /// One English sentence suitable for feeding back to the model.
    pub fn describe(&self) -> String {
        match self {
            Self::NoJson => "The answer contained no JSON object.".to_string(),
            Self::WrongSchema {
                expected,
                found: Some(found),
            } => format!("The `schema` field must be \"{expected}\" but was \"{found}\"."),
            Self::WrongSchema {
                expected,
                found: None,
            } => format!("The `schema` field is missing; it must be \"{expected}\"."),
            Self::MissingField { field } => {
                format!("The required field `{field}` is missing.")
            }
            Self::Invalid { message } => format!("The answer is invalid: {message}."),
        }
    }
}

/// Extracts the object for `expected`, checks its schema and deserializes it.
fn parse_typed<T: DeserializeOwned>(text: &str, expected: &'static str) -> Result<T, AnswerError> {
    if text.len() > MAX_ANSWER_BYTES {
        return Err(AnswerError::Invalid {
            message: "answer is larger than 256 KiB".to_string(),
        });
    }
    let Scan {
        candidates,
        problem,
    } = scan(text);
    let matching = candidates
        .iter()
        .position(|v| v.get("schema").and_then(Value::as_str) == Some(expected));
    let Some(index) = matching else {
        if let Some(message) = problem {
            return Err(AnswerError::Invalid { message });
        }
        return match candidates.first() {
            None => Err(AnswerError::NoJson),
            Some(first) => Err(AnswerError::WrongSchema {
                expected,
                found: first
                    .get("schema")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }),
        };
    };
    let value = candidates
        .into_iter()
        .nth(index)
        .expect("index is in range");
    serde_json::from_value(value).map_err(|e| {
        let message = e.to_string();
        match missing_field_name(&message) {
            Some(field) => AnswerError::MissingField { field },
            None => AnswerError::Invalid { message },
        }
    })
}

/// Reads the field name out of serde's "missing field `x`" message.
fn missing_field_name(message: &str) -> Option<String> {
    let rest = message.strip_prefix("missing field `")?;
    let end = rest.find('`')?;
    Some(rest[..end].to_string())
}

pub fn parse_plan(text: &str) -> Result<Plan, AnswerError> {
    parse_typed(text, PLAN_SCHEMA)
}

pub fn parse_decision(text: &str) -> Result<Decision, AnswerError> {
    parse_typed(text, DECISION_SCHEMA)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aituner_schema::Goal;

    const PLAN: &str = r#"{
      "schema": "aituner.plan/1",
      "goal": "cool_performance",
      "phases": [{
        "id": "p1",
        "knobs": ["cpu.co.core0"],
        "test": {"mode": "idle_only", "patterns": [{"kind": "idle", "minutes": 5}]}
      }]
    }"#;

    #[test]
    fn parses_plan_inside_prose() {
        let text = format!("Here you go:\n```json\n{PLAN}\n```");
        let plan = parse_plan(&text).unwrap();
        assert_eq!(plan.goal, Goal::CoolPerformance);
        assert_eq!(plan.phases[0].id, "p1");
    }

    #[test]
    fn parses_decision() {
        let d = parse_decision(r#"{"schema":"aituner.decision/1","explain":"ok"}"#).unwrap();
        assert_eq!(d.explain, "ok");
        assert!(d.actions.is_empty());
    }

    #[test]
    fn max_slowdown_pct_is_read_tolerantly() {
        let answer = |field: &str| {
            parse_decision(&format!(
                r#"{{"schema":"aituner.decision/1","explain":"ok"{field}}}"#
            ))
            .map(|d| (d.explain, d.max_slowdown_pct))
        };
        let ok = |pct| Ok(("ok".to_string(), pct));
        assert_eq!(answer(""), ok(None));
        for (value, expected) in [
            ("20", Some(20)),
            (r#""20""#, Some(20)),
            ("20.9", Some(20)),
            (r#"" 20.9 ""#, Some(20)),
            ("0", Some(0)),
            // Too large to hold is still "very large", not "left out".
            ("1e20", Some(u32::MAX)),
            ("null", None),
            (r#""abc""#, None),
            ("-1", None),
            ("-0.5", None),
            (r#""-3""#, None),
            (r#""NaN""#, None),
            (r#""inf""#, None),
            ("true", None),
            ("[20]", None),
            (r#"{"pct":20}"#, None),
        ] {
            assert_eq!(
                answer(&format!(r#","max_slowdown_pct":{value}"#)),
                ok(expected),
                "{value}"
            );
        }
    }

    #[test]
    fn no_json_is_error() {
        assert_eq!(parse_plan("nothing here"), Err(AnswerError::NoJson));
    }

    #[test]
    fn trailing_comma_is_syntax_error_not_missing_schema() {
        let text = r#"{"schema":"aituner.plan/1","goal":"cool_performance","phases":[{"id":"p","knobs":[],"test":{"mode":"idle_only","patterns":[{"kind":"idle","minutes":5},]}}]}"#;
        match parse_plan(text) {
            Err(AnswerError::Invalid { message }) => {
                assert!(message.contains("syntax"), "{message}")
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn truncated_answer_is_reported_as_truncated() {
        let text =
            r#"Here: {"schema":"aituner.plan/1","goal":"cool_performance","phases":[{"id":"p""#;
        match parse_plan(text) {
            Err(AnswerError::Invalid { message }) => {
                assert!(message.contains("truncated"), "{message}")
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn oversized_answer_is_invalid() {
        let text = " ".repeat(MAX_ANSWER_BYTES + 1);
        assert_eq!(
            parse_plan(&text),
            Err(AnswerError::Invalid {
                message: "answer is larger than 256 KiB".into()
            })
        );
    }

    #[test]
    fn wrong_schema_is_named() {
        let err = parse_plan(r#"{"schema":"aituner.decision/1","explain":"x"}"#).unwrap_err();
        assert_eq!(
            err,
            AnswerError::WrongSchema {
                expected: PLAN_SCHEMA,
                found: Some("aituner.decision/1".into()),
            }
        );
        let err = parse_decision(r#"{"explain":"x"}"#).unwrap_err();
        assert_eq!(
            err,
            AnswerError::WrongSchema {
                expected: DECISION_SCHEMA,
                found: None,
            }
        );
    }

    #[test]
    fn missing_required_field_is_named() {
        let err = parse_decision(r#"{"schema":"aituner.decision/1"}"#).unwrap_err();
        assert_eq!(
            err,
            AnswerError::MissingField {
                field: "explain".into()
            }
        );
    }

    #[test]
    fn other_serde_errors_are_invalid() {
        let err = parse_decision(r#"{"schema":"aituner.decision/1","explain":5}"#).unwrap_err();
        assert!(matches!(err, AnswerError::Invalid { .. }));
    }

    #[test]
    fn describe_is_one_sentence() {
        let s = AnswerError::MissingField {
            field: "explain".into(),
        }
        .describe();
        assert_eq!(s, "The required field `explain` is missing.");
    }
}
