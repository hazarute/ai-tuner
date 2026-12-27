//! Limit rules: pure checks that reject out-of-range knob values.
//!
//! Values are never clamped. A value that breaks a rule is refused with a
//! [`Rejection`] naming the rule.
//!
//! Differences and margins are computed in `i64`, so no `i32` input can
//! overflow or panic.

use crate::{Direction, Goal, KnobId, KnobSpec, Rejection};

/// Inclusive range a knob value may take under the current goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub min: i32,
    pub max: i32,
}

/// Range allowed for `spec` given its factory value and the active goal.
///
/// Starts as the safe range. If `never_above_factory` is set, or the knob may
/// exceed factory only under `highest_performance` and that goal is not active,
/// the upper bound drops to `min(safe_max, factory)`.
pub fn effective_bounds(spec: &KnobSpec, factory: i32, goal: Option<Goal>) -> Bounds {
    let max = if spec.never_above_factory
        || (spec.above_factory_requires_highest_performance
            && goal != Some(Goal::HighestPerformance))
    {
        spec.safe_max.min(factory)
    } else {
        spec.safe_max
    };
    Bounds {
        min: spec.safe_min,
        max,
    }
}

/// Whether `id` is a CPU power, current, temperature or boost limit: any
/// `cpu.` knob but the curve optimizer.
pub fn is_cpu_limit(id: &KnobId) -> bool {
    let id = id.as_str();
    id.starts_with("cpu.") && !id.starts_with("cpu.co.")
}

/// Whether factory is a ceiling of `spec`, at least outside
/// `highest_performance`.
fn factory_is_ceiling(spec: &KnobSpec) -> bool {
    spec.never_above_factory || spec.above_factory_requires_highest_performance
}

/// Checks a requested change from `current` (with last kept `lkg`) to `value`.
///
/// Rules, in order: safe range, upper bound (`never_above_factory` or goal),
/// step multiple of the distance from factory, directional per-change delta,
/// proven step above factory.
///
/// Where factory is a ceiling, a move that ends at or below it is not held to
/// the per-change delta.
pub fn check_change(
    spec: &KnobSpec,
    factory: i32,
    current: i32,
    lkg: i32,
    goal: Option<Goal>,
    value: i32,
) -> Result<(), Rejection> {
    if value < spec.safe_min || value > spec.safe_max {
        return Err(Rejection::OutOfSafeRange {
            min: spec.safe_min,
            max: spec.safe_max,
        });
    }
    if value > effective_bounds(spec, factory, goal).max {
        if spec.never_above_factory {
            return Err(Rejection::NeverAboveFactory { factory });
        }
        return Err(Rejection::GoalForbidsAboveFactory { factory });
    }
    // A zero step makes no value a valid multiple; refuse rather than panic.
    let off_step = (i64::from(value) - i64::from(factory))
        .checked_rem(i64::from(spec.step))
        .is_none_or(|r| r != 0);
    if off_step {
        return Err(Rejection::NotStepMultiple { step: spec.step });
    }
    if moved_away(spec, current, value)
        && !(factory_is_ceiling(spec) && value <= factory)
        && (i64::from(value) - i64::from(current)).abs() > i64::from(spec.max_delta_per_change)
    {
        return Err(Rejection::DeltaTooLarge {
            max: spec.max_delta_per_change,
        });
    }
    if spec.above_factory_requires_highest_performance
        && !spec.never_above_factory
        && value > factory
        && i64::from(value) - i64::from(lkg.max(factory)) > i64::from(spec.max_delta_per_change)
    {
        return Err(Rejection::StepNotProven {
            lkg,
            max: spec.max_delta_per_change,
        });
    }
    Ok(())
}

/// Checks that `value` keeps the required margin from known failure points.
///
/// For an `Increase` knob the worst failure is the largest one and `value`
/// must be at least `margin * step` above it; for `Decrease` the smallest,
/// and `value` must be at least that far below it.
///
/// A cooling knob (`factory_on_overheat`) may always hold `factory`, or
/// anything further toward stability: a failure close to factory never keeps
/// it away from the stock curve.
///
/// Where factory is a ceiling, a failure never refuses `factory`, and for a
/// CPU limit nothing below it either.
pub fn check_margin(
    spec: &KnobSpec,
    factory: i32,
    value: i32,
    failures: &[i32],
) -> Result<(), Rejection> {
    if spec.factory_on_overheat && !moved_away(spec, factory, value) {
        return Ok(());
    }
    if factory_is_ceiling(spec)
        && (value == factory || (is_cpu_limit(&spec.id) && value <= factory))
    {
        return Ok(());
    }
    let worst = match spec.stable_direction {
        Direction::Increase => failures.iter().max(),
        Direction::Decrease => failures.iter().min(),
    };
    let Some(&f) = worst else {
        return Ok(());
    };
    let gap = i64::from(spec.min_margin_steps).saturating_mul(i64::from(spec.step));
    let v = i64::from(value);
    let ok = match spec.stable_direction {
        Direction::Increase => v >= i64::from(f).saturating_add(gap),
        Direction::Decrease => v <= i64::from(f).saturating_sub(gap),
    };
    if ok {
        Ok(())
    } else {
        Err(Rejection::MarginTooSmall {
            failed_at: f,
            min_margin_steps: spec.min_margin_steps,
        })
    }
}

/// True when `value` is a move away from the stable direction of `spec`
/// compared with `from`: lower for an `Increase` knob, higher for `Decrease`.
pub fn moved_away(spec: &KnobSpec, from: i32, value: i32) -> bool {
    moved_away_in(spec.stable_direction, from, value)
}

/// Same as [`moved_away`] when only the stable direction is known.
pub fn moved_away_in(direction: Direction, from: i32, value: i32) -> bool {
    match direction {
        Direction::Increase => value < from,
        Direction::Decrease => value > from,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KnobId, Unit};

    fn spec(direction: Direction) -> KnobSpec {
        KnobSpec {
            id: KnobId::try_from("cpu.co.core0").unwrap(),
            unit: Unit::Step,
            step: 1,
            hw_min: -50,
            hw_max: 30,
            safe_min: -40,
            safe_max: 10,
            max_delta_per_change: 5,
            stable_direction: direction,
            min_margin_steps: 3,
            above_factory_requires_highest_performance: false,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }
    }

    #[test]
    fn a_knob_description_is_written_with_the_name_of_the_goal() {
        let json = serde_json::to_value(spec(Direction::Increase)).unwrap();
        assert_eq!(
            json["above_factory_requires_highest_performance"],
            serde_json::json!(false),
            "{json}"
        );
    }

    /// The field guards factory, so its former name is read and a description
    /// with neither name is refused rather than taken as unguarded.
    #[test]
    fn a_knob_description_with_the_former_field_name_still_guards_factory() {
        let mut json = serde_json::to_value(spec(Direction::Increase)).unwrap();
        let fields = json.as_object_mut().unwrap();
        fields.remove("above_factory_requires_highest_performance");
        let neither = serde_json::from_value::<KnobSpec>(json.clone());
        assert!(neither.is_err(), "{neither:?}");

        json["above_factory_requires_push_limits"] = true.into();
        let old: KnobSpec = serde_json::from_value(json).expect("the former name is read");

        assert!(old.above_factory_requires_highest_performance);
        assert_eq!(effective_bounds(&old, 0, Some(Goal::CoolQuiet)).max, 0);
        assert_eq!(
            effective_bounds(&old, 0, Some(Goal::HighestPerformance)).max,
            old.safe_max
        );
    }

    #[test]
    fn moved_away_follows_stable_direction() {
        let inc = spec(Direction::Increase);
        assert!(moved_away(&inc, 0, -5));
        assert!(!moved_away(&inc, -5, 0));
        assert!(!moved_away(&inc, 3, 3));
        let dec = spec(Direction::Decrease);
        assert!(moved_away(&dec, 100, 120));
        assert!(!moved_away(&dec, 120, 100));
        assert!(!moved_away(&dec, 3, 3));
    }

    fn ppt_spec() -> KnobSpec {
        KnobSpec {
            id: KnobId::try_from("cpu.ppt_w").unwrap(),
            unit: Unit::Watt,
            step: 1,
            hw_min: 45,
            hw_max: 1000,
            safe_min: 45,
            safe_max: 1000,
            max_delta_per_change: 25,
            stable_direction: Direction::Decrease,
            min_margin_steps: 1,
            above_factory_requires_highest_performance: false,
            never_above_factory: true,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }
    }

    fn boost_spec() -> KnobSpec {
        KnobSpec {
            id: KnobId::try_from("cpu.boost_mhz").unwrap(),
            unit: Unit::Mhz,
            step: 25,
            hw_min: 4000,
            hw_max: 6500,
            safe_min: 4000,
            safe_max: 6500,
            max_delta_per_change: 25,
            stable_direction: Direction::Decrease,
            min_margin_steps: 1,
            above_factory_requires_highest_performance: true,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }
    }

    #[test]
    fn never_above_factory_in_every_goal() {
        let ppt = ppt_spec();
        for goal in [
            Goal::CoolQuiet,
            Goal::CoolPerformance,
            Goal::HighestPerformance,
        ] {
            assert_eq!(check_change(&ppt, 1000, 1000, 1000, Some(goal), 90), Ok(()));
            assert_eq!(
                check_change(&ppt, 1000, 1000, 1000, Some(goal), 1000),
                Ok(())
            );
            assert_eq!(
                effective_bounds(&ppt, 120, Some(goal)),
                Bounds { min: 45, max: 120 }
            );
        }
        assert_eq!(
            check_change(&ppt, 120, 120, 120, Some(Goal::HighestPerformance), 121),
            Err(Rejection::NeverAboveFactory { factory: 120 })
        );
    }

    #[test]
    fn delta_applies_only_away_from_stability() {
        let ppt = ppt_spec();
        assert_eq!(
            check_change(&ppt, 1000, 1000, 1000, Some(Goal::CoolPerformance), 90),
            Ok(())
        );
        assert_eq!(
            check_change(&ppt, 1000, 90, 90, Some(Goal::CoolPerformance), 120),
            Ok(())
        );

        let co = spec(Direction::Increase);
        assert_eq!(
            check_change(&co, 0, -20, -20, Some(Goal::CoolQuiet), 0),
            Ok(())
        );
        assert_eq!(
            check_change(&co, 0, 0, 0, Some(Goal::CoolQuiet), -6),
            Err(Rejection::DeltaTooLarge { max: 5 })
        );
    }

    const GOALS: [Goal; 3] = [
        Goal::CoolQuiet,
        Goal::CoolPerformance,
        Goal::HighestPerformance,
    ];

    #[test]
    fn a_limit_returns_to_factory_in_one_step() {
        let ppt = ppt_spec();
        let boost = boost_spec();
        let co = spec(Direction::Increase);
        for goal in GOALS.map(Some) {
            assert_eq!(check_change(&ppt, 1000, 45, 45, goal, 1000), Ok(()));
            assert_eq!(check_change(&boost, 5550, 4000, 4000, goal, 5550), Ok(()));
            assert_eq!(
                check_change(&ppt, 1000, 45, 45, goal, 1001),
                Err(Rejection::OutOfSafeRange { min: 45, max: 1000 })
            );
            // The curve optimizer keeps its steps, below factory too.
            assert_eq!(
                check_change(&co, 0, 0, 0, goal, -6),
                Err(Rejection::DeltaTooLarge { max: 5 })
            );
        }
        for goal in [Goal::CoolQuiet, Goal::CoolPerformance] {
            assert_eq!(
                check_change(&boost, 5550, 4000, 4000, Some(goal), 5575),
                Err(Rejection::GoalForbidsAboveFactory { factory: 5550 })
            );
        }
        assert_eq!(
            check_change(
                &boost,
                5550,
                4000,
                4000,
                Some(Goal::HighestPerformance),
                5575
            ),
            Err(Rejection::DeltaTooLarge { max: 25 })
        );
    }

    #[test]
    fn a_failure_point_never_bars_factory() {
        let too_close = |failed_at| {
            Err(Rejection::MarginTooSmall {
                failed_at,
                min_margin_steps: 1,
            })
        };
        let ppt = ppt_spec();
        assert_eq!(check_margin(&ppt, 1000, 1000, &[70]), Ok(()));
        assert_eq!(check_margin(&ppt, 1000, 90, &[70]), Ok(()));

        let boost = boost_spec();
        assert_eq!(check_margin(&boost, 5550, 5550, &[5000]), Ok(()));
        assert_eq!(check_margin(&boost, 5550, 5000, &[5000]), Ok(()));
        assert_eq!(check_margin(&boost, 5550, 5575, &[5000]), too_close(5000));

        // No kept GPU clock offset is tested again, so only factory is free.
        let gpu = KnobSpec {
            id: KnobId::try_from("gpu.power_limit_w").unwrap(),
            ..ppt_spec()
        };
        assert_eq!(check_margin(&gpu, 285, 285, &[270]), Ok(()));
        assert_eq!(check_margin(&gpu, 285, 275, &[270]), too_close(270));
    }

    #[test]
    fn climb_above_factory_needs_proven_step() {
        let boost = boost_spec();
        assert_eq!(
            check_change(
                &boost,
                5400,
                5400,
                5400,
                Some(Goal::HighestPerformance),
                5425
            ),
            Ok(())
        );
        assert_eq!(
            check_change(
                &boost,
                5400,
                5425,
                5400,
                Some(Goal::HighestPerformance),
                5450
            ),
            Err(Rejection::StepNotProven { lkg: 5400, max: 25 })
        );
        assert_eq!(
            check_change(
                &boost,
                5400,
                5425,
                5425,
                Some(Goal::HighestPerformance),
                5450
            ),
            Ok(())
        );
        for goal in [Some(Goal::CoolQuiet), Some(Goal::CoolPerformance), None] {
            assert_eq!(
                check_change(&boost, 5400, 5400, 5400, goal, 5425),
                Err(Rejection::GoalForbidsAboveFactory { factory: 5400 })
            );
        }
    }

    #[test]
    fn knob_spec_without_new_fields_parses() {
        let raw = r#"{
            "id": "cpu.co.core0",
            "unit": "step",
            "step": 1,
            "hw_min": -50,
            "hw_max": 30,
            "safe_min": -40,
            "safe_max": 10,
            "max_delta_per_change": 5,
            "stable_direction": "increase",
            "min_margin_steps": 3,
            "above_factory_requires_push_limits": false,
            "readback": true
        }"#;
        let parsed: KnobSpec = serde_json::from_str(raw).unwrap();
        assert!(!parsed.never_above_factory);
        assert!(!parsed.factory_on_overheat);
        assert_eq!(parsed.label, None);
    }

    #[test]
    fn unit_wire_names() {
        let cases = [
            (Unit::Step, "\"step\""),
            (Unit::Mhz, "\"mhz\""),
            (Unit::Watt, "\"watt\""),
            (Unit::Ampere, "\"ampere\""),
            (Unit::Celsius, "\"celsius\""),
            (Unit::Pwm, "\"pwm\""),
        ];
        for (unit, wire) in cases {
            assert_eq!(serde_json::to_string(&unit).unwrap(), wire);
            assert_eq!(serde_json::from_str::<Unit>(wire).unwrap(), unit);
        }
    }
}
