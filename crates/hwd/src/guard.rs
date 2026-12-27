//! Limit guard. The rules live in [`aituner_schema::limits`] so the brain
//! applies exactly the same ones; this module re-exports them for hwd.

pub use aituner_schema::limits::*;

#[cfg(test)]
mod tests {
    use super::*;
    use aituner_schema::{Direction, Goal, KnobId, KnobSpec, Rejection, Unit};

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
            above_factory_requires_highest_performance: false,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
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
            above_factory_requires_highest_performance: true,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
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
            above_factory_requires_highest_performance: true,
            never_above_factory: true,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }
    }

    #[test]
    fn guard_co_out_of_range() {
        assert_eq!(
            check_change(&co(), 0, -38, -38, Some(Goal::CoolQuiet), -41),
            Err(Rejection::OutOfSafeRange { min: -40, max: 10 })
        );
        assert_eq!(
            check_change(&co(), 0, 8, 8, Some(Goal::CoolQuiet), 11),
            Err(Rejection::OutOfSafeRange { min: -40, max: 10 })
        );
    }

    #[test]
    fn guard_co_delta() {
        assert_eq!(
            check_change(&co(), 0, -10, -10, Some(Goal::CoolQuiet), -20),
            Err(Rejection::DeltaTooLarge { max: 5 })
        );
        assert_eq!(
            check_change(&co(), 0, -35, -35, Some(Goal::CoolQuiet), -40),
            Ok(())
        );
    }

    #[test]
    fn guard_boost_needs_highest_performance() {
        assert_eq!(
            check_change(&boost(), 0, 0, 0, Some(Goal::CoolQuiet), 25),
            Err(Rejection::GoalForbidsAboveFactory { factory: 0 })
        );
        assert_eq!(
            check_change(&boost(), 0, 0, 0, None, 25),
            Err(Rejection::GoalForbidsAboveFactory { factory: 0 })
        );
        assert_eq!(
            check_change(&boost(), 0, 0, 0, Some(Goal::HighestPerformance), 25),
            Ok(())
        );
        assert_eq!(
            check_change(&boost(), 0, 0, 0, Some(Goal::HighestPerformance), 30),
            Err(Rejection::NotStepMultiple { step: 25 })
        );
    }

    #[test]
    fn guard_power_above_factory() {
        assert_eq!(
            check_change(&power(), 285, 285, 285, Some(Goal::CoolPerformance), 300),
            Err(Rejection::NeverAboveFactory { factory: 285 })
        );
        assert_eq!(
            check_change(&power(), 285, 285, 285, Some(Goal::HighestPerformance), 300),
            Err(Rejection::NeverAboveFactory { factory: 285 })
        );
        // Lowering power is toward stability and bypasses the delta cap.
        assert_eq!(
            check_change(&power(), 285, 285, 285, Some(Goal::CoolQuiet), 250),
            Ok(())
        );
        // The way back to factory is one change, however far it is.
        assert_eq!(
            check_change(&power(), 285, 250, 250, Some(Goal::CoolQuiet), 285),
            Ok(())
        );
        assert_eq!(
            check_change(&power(), 285, 285, 285, Some(Goal::CoolQuiet), 260),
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
            effective_bounds(&power(), 285, Some(Goal::HighestPerformance)),
            Bounds { min: 100, max: 285 }
        );
        assert_eq!(
            effective_bounds(&boost(), 0, Some(Goal::CoolQuiet)),
            Bounds { min: 0, max: 0 }
        );
        assert_eq!(
            effective_bounds(&boost(), 0, Some(Goal::HighestPerformance)),
            Bounds { min: 0, max: 200 }
        );
    }

    #[test]
    fn guard_margin() {
        assert_eq!(
            check_margin(&co(), 0, -26, &[-30, -28]),
            Err(Rejection::MarginTooSmall {
                failed_at: -28,
                min_margin_steps: 3
            })
        );
        assert_eq!(check_margin(&co(), 0, -25, &[-30, -28]), Ok(()));
        assert_eq!(
            check_margin(&power(), 285, 310, &[310]),
            Err(Rejection::MarginTooSmall {
                failed_at: 310,
                min_margin_steps: 1
            })
        );
        assert_eq!(check_margin(&power(), 285, 309, &[310]), Ok(()));
        assert_eq!(check_margin(&co(), 0, -40, &[]), Ok(()));
    }

    #[test]
    fn guard_margin_never_refuses_a_cooling_knob_at_factory() {
        let fan = KnobSpec {
            factory_on_overheat: true,
            min_margin_steps: 13,
            safe_min: 64,
            safe_max: 255,
            ..co()
        };
        // Factory, and anything further toward stability, is always allowed.
        assert_eq!(check_margin(&fan, 150, 150, &[145]), Ok(()));
        assert_eq!(check_margin(&fan, 150, 151, &[145]), Ok(()));
        assert!(check_margin(&fan, 150, 149, &[145]).is_err());
        // Other knobs keep the plain rule.
        assert!(check_margin(&co(), 0, 0, &[-2]).is_err());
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
            check_change(
                &wide,
                0,
                i32::MAX,
                i32::MAX,
                Some(Goal::HighestPerformance),
                i32::MIN
            ),
            Err(Rejection::DeltaTooLarge { max: 5 })
        );
        let wide_step = KnobSpec {
            step: 7,
            ..wide.clone()
        };
        assert_eq!(
            check_change(
                &wide_step,
                i32::MAX,
                0,
                0,
                Some(Goal::HighestPerformance),
                i32::MIN
            ),
            Err(Rejection::NotStepMultiple { step: 7 })
        );
        assert_eq!(
            check_change(&co(), 0, 0, 0, Some(Goal::CoolQuiet), i32::MIN),
            Err(Rejection::OutOfSafeRange { min: -40, max: 10 })
        );
        let zero_step = KnobSpec { step: 0, ..co() };
        assert_eq!(
            check_change(&zero_step, 0, 0, 0, Some(Goal::CoolQuiet), 0),
            Err(Rejection::NotStepMultiple { step: 0 })
        );
        let wide_margin = KnobSpec {
            min_margin_steps: u32::MAX,
            ..wide
        };
        assert_eq!(
            check_margin(&wide_margin, 0, i32::MAX, &[i32::MAX]),
            Err(Rejection::MarginTooSmall {
                failed_at: i32::MAX,
                min_margin_steps: u32::MAX
            })
        );
    }
}
