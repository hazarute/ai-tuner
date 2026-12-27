//! Tuning plan document the model proposes.

use std::fmt;

use serde::de::{self, IgnoredAny, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::goal::{Goal, TestMode};
use crate::ids::{KnobId, MetricId};

/// Schema identifier of a tuning plan document.
pub const PLAN_SCHEMA: &str = "aituner.plan/1";

/// A tuning plan: a goal and an ordered list of phases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub schema: String,
    pub goal: Goal,
    #[serde(default)]
    pub rationale: String,
    pub phases: Vec<Phase>,
}

/// One phase of a plan: which knobs to explore and how to test them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Phase {
    pub id: String,
    pub knobs: Vec<KnobId>,
    #[serde(default)]
    pub strategy: String,
    pub test: PhaseTest,
    #[serde(default)]
    pub sampling: Sampling,
    /// Extra information only. The three log sources are always watched;
    /// this field cannot turn watching off.
    #[serde(default)]
    pub watch_logs: Vec<LogSource>,
    #[serde(default)]
    pub success: String,
    #[serde(default)]
    pub consult: ConsultRule,
}

/// Test mode and load patterns of a phase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseTest {
    pub mode: TestMode,
    pub patterns: Vec<PlannedPattern>,
}

/// One load pattern of a phase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedPattern {
    pub kind: PatternKind,
    #[serde(default)]
    pub core: CoreSelector,
    pub minutes: u32,
    #[serde(default)]
    pub period_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatternKind {
    CpuSingleCoreLight,
    CpuSingleCoreHeavy,
    CpuAllCoreHeavy,
    CpuTransitions,
    Idle,
}

/// Which cores a pattern runs on. Wire form: absent or `"all"`, `"each"`,
/// or a core number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoreSelector {
    #[default]
    All,
    Each,
    One(u32),
}

impl Serialize for CoreSelector {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => s.serialize_str("all"),
            Self::Each => s.serialize_str("each"),
            Self::One(n) => s.serialize_u32(*n),
        }
    }
}

impl<'de> Deserialize<'de> for CoreSelector {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = CoreSelector;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(r#""all", "each" or a core number"#)
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<CoreSelector, E> {
                match v {
                    "all" => Ok(CoreSelector::All),
                    "each" => Ok(CoreSelector::Each),
                    _ => Err(E::invalid_value(de::Unexpected::Str(v), &self)),
                }
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<CoreSelector, E> {
                u32::try_from(v)
                    .map(CoreSelector::One)
                    .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(v), &self))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<CoreSelector, E> {
                u32::try_from(v)
                    .map(CoreSelector::One)
                    .map_err(|_| E::invalid_value(de::Unexpected::Signed(v), &self))
            }
        }
        d.deserialize_any(V)
    }
}

/// How often and what to sample during a phase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sampling {
    pub interval_s: u32,
    /// Empty means all telemetry. Strings that are not valid metric ids are
    /// dropped when reading.
    #[serde(deserialize_with = "tolerant_metrics")]
    pub metrics: Vec<MetricId>,
}

impl Default for Sampling {
    fn default() -> Self {
        Self {
            interval_s: 2,
            metrics: Vec::new(),
        }
    }
}

fn tolerant_metrics<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<MetricId>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Item {
        Text(String),
        Other(IgnoredAny),
    }
    let items = Vec::<Item>::deserialize(d)?;
    Ok(items
        .into_iter()
        .filter_map(|item| match item {
            Item::Text(s) => MetricId::try_from(s).ok(),
            Item::Other(_) => None,
        })
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogSource {
    Mce,
    NvidiaXid,
    ComputeMismatch,
}

/// When the plan wants to be consulted again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConsultRule {
    pub after_minutes: u32,
    pub on: Vec<ConsultTrigger>,
}

impl Default for ConsultRule {
    fn default() -> Self {
        Self {
            after_minutes: 30,
            on: vec![ConsultTrigger::PhaseEnd, ConsultTrigger::ErrorEvent],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsultTrigger {
    PhaseEnd,
    ErrorEvent,
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONCRETE: &str = r#"{
  "schema": "aituner.plan/1",
  "goal": "cool_performance",
  "rationale": "…",
  "phases": [
    {
      "id": "cpu-co-sweep",
      "knobs": ["cpu.co.core0", "cpu.co.core1"],
      "strategy": "Kullanıcıya okunur açıklama",
      "test": {
        "mode": "idle_only",
        "patterns": [
          {"kind": "cpu_single_core_light", "core": "each", "minutes": 10},
          {"kind": "cpu_all_core_heavy", "minutes": 10},
          {"kind": "idle", "minutes": 5}
        ]
      },
      "sampling": {"interval_s": 2, "metrics": ["cpu.temp_c", "cpu.core0.freq_mhz", "cpu.package_w"]},
      "watch_logs": ["mce", "nvidia_xid", "compute_mismatch"],
      "success": "Yük doğrulaması hatasız ve günlükte hata yok",
      "consult": {"after_minutes": 30, "on": ["phase_end", "error_event"]}
    }
  ]
}"#;

    #[test]
    fn concrete_plan_example_parses() {
        let plan: Plan = serde_json::from_str(CONCRETE).unwrap();
        assert_eq!(plan.schema, PLAN_SCHEMA);
        assert_eq!(plan.goal, Goal::CoolPerformance);
        let phase = &plan.phases[0];
        assert_eq!(phase.id, "cpu-co-sweep");
        assert_eq!(phase.knobs.len(), 2);
        assert_eq!(phase.test.mode, TestMode::IdleOnly);
        let p = &phase.test.patterns;
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].kind, PatternKind::CpuSingleCoreLight);
        assert_eq!(p[0].core, CoreSelector::Each);
        assert_eq!(p[0].minutes, 10);
        assert_eq!(p[1].kind, PatternKind::CpuAllCoreHeavy);
        assert_eq!(p[1].core, CoreSelector::All);
        assert_eq!(p[2].kind, PatternKind::Idle);
        assert_eq!(p[2].minutes, 5);
        assert_eq!(phase.sampling.interval_s, 2);
        assert_eq!(phase.sampling.metrics.len(), 3);
        assert_eq!(phase.watch_logs.len(), 3);
        assert_eq!(phase.consult.after_minutes, 30);
        let back: Plan = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(back, plan);
    }

    #[test]
    fn invalid_metric_is_dropped() {
        let s: Sampling =
            serde_json::from_str(r#"{"metrics":["cpu.temp_c","cpu.coreN.freq_mhz",7]}"#).unwrap();
        assert_eq!(s.metrics, vec![MetricId::try_from("cpu.temp_c").unwrap()]);
    }

    #[test]
    fn plan_defaults_fill_optional_fields() {
        let plan: Plan = serde_json::from_str(
            r#"{"schema":"aituner.plan/1","goal":"highest_performance","phases":[{"id":"a","knobs":[],
                "test":{"mode":"normal_use","patterns":[{"kind":"idle","minutes":1}]}}]}"#,
        )
        .unwrap();
        let p = &plan.phases[0];
        assert_eq!(plan.rationale, "");
        assert_eq!(p.sampling, Sampling::default());
        assert_eq!(p.sampling.interval_s, 2);
        assert!(p.sampling.metrics.is_empty());
        assert!(p.watch_logs.is_empty());
        assert_eq!(p.consult.after_minutes, 30);
        assert_eq!(
            p.consult.on,
            vec![ConsultTrigger::PhaseEnd, ConsultTrigger::ErrorEvent]
        );
        assert_eq!(p.test.patterns[0].core, CoreSelector::All);
        assert_eq!(p.test.patterns[0].period_ms, None);
    }

    #[test]
    fn partial_sampling_object_parses() {
        let s: Sampling = serde_json::from_str(r#"{"interval_s":5}"#).unwrap();
        assert_eq!(s.interval_s, 5);
        assert!(s.metrics.is_empty());
        let c: ConsultRule = serde_json::from_str(r#"{"after_minutes":10}"#).unwrap();
        assert_eq!(c.after_minutes, 10);
        assert_eq!(c.on.len(), 2);
    }

    #[test]
    fn unknown_fields_ignored() {
        let plan: Plan = serde_json::from_str(
            r#"{"schema":"aituner.plan/1","goal":"cool_quiet","bogus":1,"phases":[{"id":"a","knobs":[],"x":2,
                "test":{"mode":"idle_only","y":3,"patterns":[{"kind":"idle","minutes":1,"z":4}]}}]}"#,
        )
        .unwrap();
        assert_eq!(plan.phases.len(), 1);
    }

    #[test]
    fn core_selector_wire() {
        for (sel, wire) in [
            (CoreSelector::All, r#""all""#),
            (CoreSelector::Each, r#""each""#),
            (CoreSelector::One(3), "3"),
        ] {
            assert_eq!(serde_json::to_string(&sel).unwrap(), wire);
            assert_eq!(serde_json::from_str::<CoreSelector>(wire).unwrap(), sel);
        }
        assert!(serde_json::from_str::<CoreSelector>(r#""some""#).is_err());
        assert!(serde_json::from_str::<CoreSelector>("-1").is_err());
        assert!(serde_json::from_str::<CoreSelector>("1.5").is_err());
    }

    #[test]
    fn small_types_round_trip() {
        for k in [
            PatternKind::CpuSingleCoreLight,
            PatternKind::CpuSingleCoreHeavy,
            PatternKind::CpuAllCoreHeavy,
            PatternKind::CpuTransitions,
            PatternKind::Idle,
        ] {
            let j = serde_json::to_string(&k).unwrap();
            assert_eq!(serde_json::from_str::<PatternKind>(&j).unwrap(), k);
        }
        for l in [
            LogSource::Mce,
            LogSource::NvidiaXid,
            LogSource::ComputeMismatch,
        ] {
            let j = serde_json::to_string(&l).unwrap();
            assert_eq!(serde_json::from_str::<LogSource>(&j).unwrap(), l);
        }
        assert_eq!(
            serde_json::to_string(&LogSource::NvidiaXid).unwrap(),
            r#""nvidia_xid""#
        );
        let s = Sampling {
            interval_s: 9,
            metrics: vec![MetricId::try_from("cpu.temp_c").unwrap()],
        };
        let back: Sampling = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        let c = ConsultRule::default();
        let back: ConsultRule = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }
}
