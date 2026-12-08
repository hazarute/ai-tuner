//! Decision document the model returns after a consultation.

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
            "actions": [{"knob": "cpu.co.core0", "value": -20}],
            "mark_done": [{"knob": "cpu.co.core1", "final": -18}],
            "explain": "core1 is stable at -18",
            "next_consult_minutes": 30
        }"#;
        let d: Decision = serde_json::from_str(json).unwrap();
        assert_eq!(d.schema, DECISION_SCHEMA);
        assert_eq!(d.actions[0].value, -20);
        assert_eq!(d.mark_done[0].final_value, -18);
        assert_eq!(d.plan_revision, None);
        assert_eq!(d.next_consult_minutes, Some(30));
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
