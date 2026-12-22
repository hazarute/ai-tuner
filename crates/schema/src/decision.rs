//! Decision document the model returns after a consultation.

use std::fmt;

use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::ids::KnobId;
use crate::knob::KnobChange;
use crate::plan::Plan;

/// Schema identifier of a decision document.
pub const DECISION_SCHEMA: &str = "aituner.decision/1";

/// The model's answer to a consultation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub schema: String,
    #[serde(default)]
    pub actions: Vec<KnobChange>,
    #[serde(default)]
    pub mark_done: Vec<MarkDone>,
    #[serde(default)]
    pub plan_revision: Option<Plan>,
    pub explain: String,
    #[serde(default)]
    pub next_consult_minutes: Option<u32>,
    /// Performance loss in percent the model accepts for a lowered limit.
    #[serde(
        default,
        deserialize_with = "tolerant_pct",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_slowdown_pct: Option<u32>,
}

/// Reads a percentage from a number or a numeric string, rounded down.
/// Anything else counts as left out, so it never spoils the answer.
fn tolerant_pct<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    deserializer.deserialize_any(Pct)
}

struct Pct;

impl Pct {
    fn of(value: f64) -> Option<u32> {
        // The cast rounds down and stops at `u32::MAX`.
        (value.is_finite() && value >= 0.0).then_some(value as u32)
    }
}

impl<'de> Visitor<'de> for Pct {
    type Value = Option<u32>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a percentage")
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Self::of(value as f64))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Self::of(value as f64))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(Self::of(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(value.trim().parse().ok().and_then(Self::of))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

/// Declares a knob finished at its final value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkDone {
    pub knob: KnobId,
    #[serde(rename = "final")]
    pub final_value: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_decision_example_parses() {
        let json = r#"{
  "schema": "aituner.decision/1",
  "actions": [{"knob": "cpu.co.core3", "value": -20}],
  "mark_done": [{"knob": "cpu.co.core5", "final": -18}],
  "plan_revision": null,
  "explain": "3. çekirdek -15'te 2 saat sorunsuz. -20 deniyorum.",
  "next_consult_minutes": 45
}"#;
        let d: Decision = serde_json::from_str(json).unwrap();
        assert_eq!(d.schema, DECISION_SCHEMA);
        assert_eq!(d.actions[0].value, -20);
        assert_eq!(d.mark_done[0].final_value, -18);
        assert_eq!(d.plan_revision, None);
        assert_eq!(d.next_consult_minutes, Some(45));
        let back: Decision = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert_eq!(back, d);
        assert!(
            serde_json::to_string(&d)
                .unwrap()
                .contains(r#""final":-18"#)
        );
    }

    #[test]
    fn minimal_decision_and_unknown_fields() {
        let d: Decision =
            serde_json::from_str(r#"{"schema":"aituner.decision/1","explain":"x","extra":1}"#)
                .unwrap();
        assert!(d.actions.is_empty() && d.mark_done.is_empty());
        assert!(serde_json::from_str::<Decision>(r#"{"schema":"aituner.decision/1"}"#).is_err());
    }
}
