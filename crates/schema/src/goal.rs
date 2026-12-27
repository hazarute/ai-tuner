//! User-selected tuning goal and test mode.

use serde::{Deserialize, Serialize};

/// Tuning goal chosen by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Goal {
    CoolQuiet,
    CoolPerformance,
    /// Stored and sent as `push_limits` by earlier versions: still read.
    #[serde(alias = "push_limits")]
    HighestPerformance,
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
    fn the_former_name_of_a_goal_is_still_read() {
        assert_eq!(
            serde_json::from_str::<Goal>("\"push_limits\"").unwrap(),
            Goal::HighestPerformance
        );
    }

    #[test]
    fn goal_wire_names() {
        assert_eq!(
            serde_json::to_string(&Goal::HighestPerformance).unwrap(),
            "\"highest_performance\""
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
