//! Limit guard: pure checks that reject out-of-range knob values.
//!
//! Values are never clamped. A value that breaks a rule is refused with a
//! [`Rejection`] naming the rule.
//!
//! Differences and margins are computed in `i64`, so no `i32` input can
//! overflow or panic.

use aituner_schema::{Direction, Goal, KnobSpec, Rejection};

/// Inclusive range a knob value may take under the current goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub min: i32,
    pub max: i32,
}

/// Range allowed for `spec` given its factory value and the active goal.
///
/// Starts as the safe range. If the knob may exceed factory only under
/// `push_limits` and that goal is not active, the upper bound drops to
/// `min(safe_max, factory)`.
pub fn effective_bounds(spec: &KnobSpec, factory: i32, goal: Option<Goal>) -> Bounds {
    let max = if spec.above_factory_requires_push_limits && goal != Some(Goal::PushLimits) {
        spec.safe_max.min(factory)
    } else {
        spec.safe_max
    };
    Bounds {
        min: spec.safe_min,
        max,
    }
}

/// Checks a requested change from `current` to `value`.
///
/// Rules, in order: safe range, goal's upper bound, step multiple of the
/// distance from factory, per-change delta.
pub fn check_change(
    spec: &KnobSpec,
    factory: i32,
    current: i32,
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
        return Err(Rejection::GoalForbidsAboveFactory { factory });
    }
    // A zero step makes no value a valid multiple; refuse rather than panic.
    let off_step = (i64::from(value) - i64::from(factory))
        .checked_rem(i64::from(spec.step))
        .is_none_or(|r| r != 0);
    if off_step {
        return Err(Rejection::NotStepMultiple { step: spec.step });
    }
    if (i64::from(value) - i64::from(current)).abs() > i64::from(spec.max_delta_per_change) {
        return Err(Rejection::DeltaTooLarge {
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
pub fn check_margin(spec: &KnobSpec, value: i32, failures: &[i32]) -> Result<(), Rejection> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use aituner_schema::{KnobId, Unit};

    /// Curve Optimizer, as in the simulator's factory table.
    fn co() -> KnobSpec {
        KnobSpec {
            id: KnobId::try_from("cpu.co.core0").unwrap(),
            unit: Unit::Step,
            step: 1,
            hw_min: -50,
            hw_max: 30,
            safe_min: -40,
            safe_max: 10,
            max_delta_per_change: 5,
            stable_direction: Direction::Increase,
            min_margin_steps: 3,
            above_factory_requires_push_limits: false,
            readback: true,
        }
    }

    /// CPU boost override, as in the simulator's factory table.
    fn boost() -> KnobSpec {
        KnobSpec {
            id: KnobId::try_from("cpu.boost_override_mhz").unwrap(),
            unit: Unit::Mhz,
            step: 25,
            hw_min: 0,
            hw_max: 200,
            safe_min: 0,
            safe_max: 200,
            max_delta_per_change: 50,
            stable_direction: Direction::Decrease,
            min_margin_steps: 1,
            above_factory_requires_push_limits: true,
            readback: true,
        }
    }

    /// GPU power limit, as in the simulator's factory table (factory 285 W).
    fn power() -> KnobSpec {
        KnobSpec {
            id: KnobId::try_from("gpu.power_limit_w").unwrap(),
            unit: Unit::Watt,
            step: 1,
            hw_min: 100,
            hw_max: 314,
            safe_min: 100,
            safe_max: 314,
            max_delta_per_change: 30,
            stable_direction: Direction::Decrease,
            min_margin_steps: 1,
            above_factory_requires_push_limits: true,
            readback: true,
        }
    }

    #[test]
    fn guard_co_out_of_range() {
        assert_eq!(
            check_change(&co(), 0, -38, Some(Goal::CoolQuiet), -41),
            Err(Rejection::OutOfSafeRange { min: -40, max: 10 })
        );
        assert_eq!(
            check_change(&co(), 0, 8, Some(Goal::CoolQuiet), 11),
            Err(Rejection::OutOfSafeRange { min: -40, max: 10 })
        );
    }

    #[test]
    fn guard_co_delta() {
        assert_eq!(
            check_change(&co(), 0, -10, Some(Goal::CoolQuiet), -20),
            Err(Rejection::DeltaTooLarge { max: 5 })
        );
        assert_eq!(
            check_change(&co(), 0, -35, Some(Goal::CoolQuiet), -40),
            Ok(())
        );
    }

    #[test]
    fn guard_boost_needs_push() {
        assert_eq!(
            check_change(&boost(), 0, 0, Some(Goal::CoolQuiet), 25),
            Err(Rejection::GoalForbidsAboveFactory { factory: 0 })
        );
        assert_eq!(
            check_change(&boost(), 0, 0, None, 25),
            Err(Rejection::GoalForbidsAboveFactory { factory: 0 })
        );
        assert_eq!(
            check_change(&boost(), 0, 0, Some(Goal::PushLimits), 25),
            Ok(())
        );
        assert_eq!(
            check_change(&boost(), 0, 0, Some(Goal::PushLimits), 30),
            Err(Rejection::NotStepMultiple { step: 25 })
        );
    }

    #[test]
    fn guard_power_above_factory() {
        assert_eq!(
            check_change(&power(), 285, 285, Some(Goal::CoolPerformance), 300),
            Err(Rejection::GoalForbidsAboveFactory { factory: 285 })
        );
        assert_eq!(
            check_change(&power(), 285, 285, Some(Goal::PushLimits), 300),
            Ok(())
        );
        assert_eq!(
            check_change(&power(), 285, 285, Some(Goal::CoolQuiet), 250),
            Err(Rejection::DeltaTooLarge { max: 30 })
        );
        assert_eq!(
            check_change(&power(), 285, 285, Some(Goal::CoolQuiet), 260),
            Ok(())
        );
    }

    #[test]
    fn guard_effective_bounds() {
        assert_eq!(
            effective_bounds(&power(), 285, Some(Goal::CoolQuiet)),
            Bounds { min: 100, max: 285 }
        );
        assert_eq!(
            effective_bounds(&power(), 285, Some(Goal::PushLimits)),
            Bounds { min: 100, max: 314 }
        );
    }

    #[test]
    fn guard_margin() {
        assert_eq!(
            check_margin(&co(), -26, &[-30, -28]),
            Err(Rejection::MarginTooSmall {
                failed_at: -28,
                min_margin_steps: 3
            })
        );
        assert_eq!(check_margin(&co(), -25, &[-30, -28]), Ok(()));
        assert_eq!(
            check_margin(&power(), 310, &[310]),
            Err(Rejection::MarginTooSmall {
                failed_at: 310,
                min_margin_steps: 1
            })
        );
        assert_eq!(check_margin(&power(), 309, &[310]), Ok(()));
        assert_eq!(check_margin(&co(), -40, &[]), Ok(()));
    }

    /// Extreme inputs must be refused, not overflow or panic.
    #[test]
    fn guard_extreme_inputs_reject() {
        // Spec whose safe range covers all of i32, so only later rules can fire.
        let wide = KnobSpec {
            safe_min: i32::MIN,
            safe_max: i32::MAX,
            hw_min: i32::MIN,
            hw_max: i32::MAX,
            ..co()
        };
        assert_eq!(
            check_change(&wide, 0, i32::MAX, Some(Goal::PushLimits), i32::MIN),
            Err(Rejection::DeltaTooLarge { max: 5 })
        );
        let wide_step = KnobSpec {
            step: 7,
            ..wide.clone()
        };
        assert_eq!(
            check_change(&wide_step, i32::MAX, 0, Some(Goal::PushLimits), i32::MIN),
            Err(Rejection::NotStepMultiple { step: 7 })
        );
        assert_eq!(
            check_change(&co(), 0, 0, Some(Goal::CoolQuiet), i32::MIN),
            Err(Rejection::OutOfSafeRange { min: -40, max: 10 })
        );
        let zero_step = KnobSpec { step: 0, ..co() };
        assert_eq!(
            check_change(&zero_step, 0, 0, Some(Goal::CoolQuiet), 0),
            Err(Rejection::NotStepMultiple { step: 0 })
        );
        let wide_margin = KnobSpec {
            min_margin_steps: u32::MAX,
            ..wide
        };
        assert_eq!(
            check_margin(&wide_margin, i32::MAX, &[i32::MAX]),
            Err(Rejection::MarginTooSmall {
                failed_at: i32::MAX,
                min_margin_steps: u32::MAX
            })
        );
    }
}
