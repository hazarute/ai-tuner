//! Validated identifiers for knobs and metrics.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Error returned when a string does not follow the identifier grammar
/// `^[a-z0-9_]+(\.[a-z0-9_]+)+$`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdError(pub String);

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid identifier {:?}: expected dot-separated segments of [a-z0-9_], at least two",
            self.0
        )
    }
}

impl std::error::Error for IdError {}

/// Checks the identifier grammar `^[a-z0-9_]+(\.[a-z0-9_]+)+$` without a regex.
fn valid_id(s: &str) -> bool {
    let mut segments = 0;
    for segment in s.split('.') {
        if segment.is_empty()
            || !segment
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

macro_rules! validated_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Returns the identifier as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<&str> for $name {
            type Error = IdError;

            fn try_from(s: &str) -> Result<Self, Self::Error> {
                if valid_id(s) {
                    Ok(Self(s.to_owned()))
                } else {
                    Err(IdError(s.to_owned()))
                }
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(s: String) -> Result<Self, Self::Error> {
                if valid_id(&s) { Ok(Self(s)) } else { Err(IdError(s)) }
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::try_from(s)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

validated_id!(
    /// Identifier of a tuning knob, e.g. `cpu.co.core3`.
    KnobId
);

validated_id!(
    /// Identifier of a telemetry metric, e.g. `cpu.temp.tctl`.
    MetricId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knob_id_accepts_grammar() {
        for s in [
            "cpu.co.core3",
            "cpu.boost_override_mhz",
            "gpu.vf_offset_mhz.p22",
        ] {
            assert!(KnobId::try_from(s).is_ok(), "{s}");
        }
    }

    #[test]
    fn knob_id_rejects_bad() {
        for s in ["", "cpu", "CPU.co", "cpu..co", "cpu.co.", "cpu co.x"] {
            assert!(KnobId::try_from(s).is_err(), "{s}");
        }
    }

    #[test]
    fn knob_id_serde_validates() {
        assert!(serde_json::from_str::<KnobId>("\"bad\"").is_err());
        assert_eq!(
            serde_json::to_string(&KnobId::try_from("cpu.co.core0").unwrap()).unwrap(),
            "\"cpu.co.core0\""
        );
    }
}
