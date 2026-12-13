//! The lowest PWM value a fan curve point may hold, by temperature.

/// Curve anchors as (millidegrees Celsius, fan speed in percent). Between two
/// anchors the speed is linear; outside them the nearest one holds.
const ANCHORS: [(i64, i64); 5] = [
    (40_000, 20),
    (60_000, 30),
    (70_000, 50),
    (80_000, 75),
    (85_000, 100),
];

/// Highest temperature at which a fan may be allowed to stand still.
const STOP_MAX_C: f64 = 45.0;

/// Full speed as a raw PWM value.
pub(crate) const PWM_FULL: i32 = 255;

/// Lowest raw PWM value (0..=255) a curve point may hold when the fan keeps
/// that speed up to `temp_c`.
///
/// `stop_allowed` says the fan already stands still there from the factory;
/// it lowers the floor to 0, but never above 45 degrees. A temperature that
/// is not a finite number demands full speed.
pub fn floor_pwm(temp_c: f64, stop_allowed: bool) -> i32 {
    if !temp_c.is_finite() {
        return PWM_FULL;
    }
    if stop_allowed && temp_c <= STOP_MAX_C {
        return 0;
    }
    let (first, last) = (ANCHORS[0], ANCHORS[ANCHORS.len() - 1]);
    // Integer arithmetic keeps the rounding exact; a fraction of a millidegree
    // counts as the warmer value.
    let t = ((temp_c * 1000.0).ceil() as i64).clamp(first.0, last.0);
    let (low, high) = ANCHORS
        .windows(2)
        .map(|pair| (pair[0], pair[1]))
        .find(|(_, high)| t <= high.0)
        .unwrap_or((last, last));
    let span = (high.0 - low.0).max(1);
    let percent_times_span = low.1 * span + (high.1 - low.1) * (t - low.0);
    let full = 100 * span;
    let raw = (percent_times_span * i64::from(PWM_FULL) + full - 1) / full;
    i32::try_from(raw).unwrap_or(PWM_FULL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_curve_values() {
        for (temp_c, raw) in [
            (30.0, 51),
            (40.0, 51),
            (50.0, 64),
            (60.0, 77),
            (70.0, 128),
            (80.0, 192),
            (85.0, 255),
            (90.0, 255),
        ] {
            assert_eq!(floor_pwm(temp_c, false), raw, "{temp_c} C");
        }
        assert_eq!(floor_pwm(40.0, true), 0);
    }

    #[test]
    fn stop_is_ignored_above_the_stop_temperature() {
        assert_eq!(floor_pwm(45.0, true), 0);
        assert_eq!(floor_pwm(45.5, true), floor_pwm(45.5, false));
        assert_eq!(floor_pwm(85.0, true), 255);
    }

    #[test]
    fn unusable_temperature_demands_full_speed() {
        assert_eq!(floor_pwm(f64::NAN, false), 255);
        assert_eq!(floor_pwm(f64::INFINITY, true), 255);
    }
}
