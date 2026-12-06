//! User-selected tuning goal and test mode.

use serde::{Deserialize, Serialize};

/// Tuning goal chosen by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Goal {
    CoolQuiet,
    CoolPerformance,
    PushLimits,
}

/// How the system is exercised while a candidate setting is tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestMode {
    IdleOnly,
    NormalUse,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_wire_names() {
        assert_eq!(
            serde_json::to_string(&Goal::PushLimits).unwrap(),
            "\"push_limits\""
        );
        assert_eq!(
            serde_json::from_str::<Goal>("\"cool_quiet\"").unwrap(),
            Goal::CoolQuiet
        );
        assert_eq!(
            serde_json::to_string(&TestMode::IdleOnly).unwrap(),
            "\"idle_only\""
        );
    }
}
