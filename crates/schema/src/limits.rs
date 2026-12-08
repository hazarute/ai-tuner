//! Limit rules: pure checks that reject out-of-range knob values.
//!
//! Values are never clamped. A value that breaks a rule is refused with a
//! [`Rejection`] naming the rule.
//!
//! Differences and margins are computed in `i64`, so no `i32` input can
//! overflow or panic.

use crate::{Direction, Goal, KnobSpec, Rejection};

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
            above_factory_requires_push_limits: false,
            readback: true,
        }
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
}
