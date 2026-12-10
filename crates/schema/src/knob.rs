//! Tuning knob description, state and change requests.

use serde::{Deserialize, Serialize};

use crate::ids::KnobId;

/// Unit of a knob value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Step,
    Mhz,
    Watt,
    Ampere,
    Celsius,
    Pwm,
}

/// Direction in which changing the value moves toward stability.
/// `Increase` for Curve Optimizer, `Decrease` for power and boost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Increase,
    Decrease,
}

/// Static description of a knob and its limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnobSpec {
    pub id: KnobId,
    pub unit: Unit,
    pub step: i32,
    pub hw_min: i32,
    pub hw_max: i32,
    pub safe_min: i32,
    pub safe_max: i32,
    pub max_delta_per_change: i32,
    pub stable_direction: Direction,
    pub min_margin_steps: u32,
    pub above_factory_requires_push_limits: bool,
    #[serde(default)]
    pub never_above_factory: bool,
    #[serde(default)]
    pub factory_on_overheat: bool,
    #[serde(default)]
    pub label: Option<String>,
    pub readback: bool,
}

/// Current state of a knob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnobState {
    pub spec: KnobSpec,
    pub factory: i32,
    pub lkg: i32,
    pub current: i32,
    pub effective_min: i32,
    pub effective_max: i32,
}

/// Request to set one knob to an integer value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnobChange {
    pub knob: KnobId,
    pub value: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knob_change_rejects_non_integer() {
        assert!(
            serde_json::from_str::<KnobChange>(r#"{"knob":"cpu.co.core3","value":-20.5}"#).is_err()
        );
        assert!(
            serde_json::from_str::<KnobChange>(r#"{"knob":"cpu.co.core3","value":-20}"#).is_ok()
        );
    }
}
