//! Whether a fan curve stays fast enough between its points, not only at them.

use crate::floor::floor_pwm;

/// Distance between the temperatures looked at inside a segment. It takes in
/// every whole, half and quarter degree a sensor can report.
const STEP_C: f64 = 0.125;

/// Differences up to this are floating point noise, not a slower fan.
const NOISE: f64 = 1e-9;

/// A place where a curve runs slower than it must.
pub(crate) struct Shortfall {
    /// Index of the lower point of the segment, from 0.
    pub segment: usize,
    pub temp_c: f64,
    pub speed: f64,
    pub needed: f64,
}

/// The place where `next` is furthest below what it must hold. `segment` is
/// the index of its lower point, from 0. All slices have the same length.
///
/// A curve is linear between its points. At every temperature `next` must be
/// at least the lowest of the temperature floor, `factory` and `base`, the set
/// the change starts from. `base` is in there so that a set which is already
/// too slow never blocks a change that does not slow it further. The floor
/// and `factory` can cross inside a segment, so its ends are not enough.
pub(crate) fn worst_shortfall(
    temps_c: &[f64],
    factory: &[i32],
    base: &[i32],
    next: &[i32],
) -> Option<Shortfall> {
    let mut worst: Option<Shortfall> = None;
    let mut most = 0.0;
    for (segment, ends) in temps_c.windows(2).enumerate() {
        let (low, high) = (ends[0], ends[1]);
        // Two points at one temperature leave nothing between them. Such a
        // point may be in no checked segment; it is held by its own floor in
        // `write_knob`.
        if low >= high {
            continue;
        }
        let stops = factory[segment] == 0;
        let first = (low / STEP_C).floor() as i64 + 1;
        let inside = (first..)
            .map(|step| step as f64 * STEP_C)
            .take_while(|&t| t < high);
        for temp_c in std::iter::once(low).chain(inside).chain([high]) {
            let at = |curve: &[i32]| {
                let (from, to) = (f64::from(curve[segment]), f64::from(curve[segment + 1]));
                from + (to - from) * (temp_c - low) / (high - low)
            };
            let needed = f64::from(floor_pwm(temp_c, stops))
                .min(at(factory))
                .min(at(base));
            let speed = at(next);
            let short = needed - speed;
            // Of two equal shortfalls the first is kept.
            if short > most + NOISE {
                most = short;
                worst = Some(Shortfall {
                    segment,
                    temp_c,
                    speed,
                    needed,
                });
            }
        }
    }
    worst
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: [f64; 5] = [30.0, 50.0, 60.0, 70.0, 75.0];

    #[test]
    fn slowing_a_point_after_a_slow_one_is_caught_between_them() {
        for first in [255, 20] {
            let factory = [first, 40, 255, 255, 255];
            let worst =
                worst_shortfall(&T, &factory, &factory, &[first, 40, 191, 255, 255]).unwrap();
            assert_eq!((worst.segment, worst.temp_c), (1, 51.125));
            assert!((worst.speed - 56.9875).abs() < 1e-6);
            assert!((worst.needed - 64.1875).abs() < 1e-6);
        }
    }

    #[test]
    fn ordinary_quiet_curves_keep_their_whole_range() {
        // (temperatures, factory, every offered point at its lowest)
        let curves = [
            (
                [40.0, 55.0, 70.0, 85.0, 101.0],
                [127, 127, 178, 255, 255],
                [71, 127, 178, 255, 255],
            ),
            (
                [20.0, 70.0, 75.0, 75.0, 100.0],
                [51, 178, 255, 255, 255],
                [51, 160, 160, 255, 255],
            ),
            (
                [30.0, 70.0, 70.0, 70.0, 100.0],
                [153, 255, 255, 255, 255],
                [128, 128, 128, 255, 255],
            ),
        ];
        for (temps, factory, next) in curves {
            assert!(
                worst_shortfall(&temps, &factory, &factory, &next).is_none(),
                "{factory:?}"
            );
        }
    }

    #[test]
    fn a_fan_that_stands_still_from_the_factory_may_do_so_up_to_the_stop_temperature() {
        let temps = [30.0, 45.0, 60.0, 85.0];
        let factory = [0, 100, 150, 255];
        assert!(worst_shortfall(&temps, &factory, &factory, &[0, 77, 150, 255]).is_none());
    }

    #[test]
    fn a_set_that_is_already_too_slow_blocks_neither_the_same_nor_a_faster_one() {
        let factory = [255, 40, 255, 255, 255];
        let base = [255, 40, 191, 255, 255];
        assert!(worst_shortfall(&T, &factory, &base, &base).is_none());
        assert!(worst_shortfall(&T, &factory, &base, &[255, 40, 200, 255, 255]).is_none());
        assert!(worst_shortfall(&T, &factory, &base, &[255, 40, 190, 255, 255]).is_some());
    }

    /// A linear congruential generator, so that the curves are the same on
    /// every run.
    struct Random(u64);

    impl Random {
        fn within(&mut self, low: i32, high: i32) -> i32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            // The high bits are the ones that are well mixed.
            low + ((self.0 >> 33) % (high - low + 1) as u64) as i32
        }
    }

    #[test]
    fn values_accepted_step_by_step_are_accepted_from_factory_at_once() {
        let mut random = Random(1);
        let mut refused = 0;
        for _ in 0..2000 {
            let mut degrees = [0; 4].map(|_| random.within(25, 95));
            degrees.sort_unstable();
            let mut temps = [f64::from(degrees[3].max(random.within(60, 105))); 5];
            for (temp, degree) in temps.iter_mut().zip(degrees) {
                *temp = f64::from(degree);
            }
            let mut factory = [255; 5];
            for speed in &mut factory[..4] {
                *speed = random.within(0, 255);
            }
            let floor = |i: usize| floor_pwm(temps[i + 1], factory[i] == 0);
            // The points the module would offer.
            let offered: Vec<usize> = (0..4)
                .filter(|&i| factory[i] >= floor(i) && factory[i + 1] >= floor(i))
                .collect();
            if offered.is_empty() {
                continue;
            }
            let mut current = factory;
            for _ in 0..8 {
                let i = offered[random.within(0, offered.len() as i32 - 1) as usize];
                let value = random.within(floor(i), 255);
                let mut next = current;
                next[i] = value;
                if worst_shortfall(&temps, &factory, &current, &next).is_some() {
                    assert!(
                        value < current[i],
                        "{temps:?} {factory:?}: {current:?} to {next:?} only speeds up"
                    );
                    refused += 1;
                    continue;
                }
                current = next;
                assert!(
                    worst_shortfall(&temps, &factory, &factory, &current).is_none(),
                    "{temps:?} {factory:?}: {current:?}"
                );
            }
        }
        assert!(refused >= 100, "only {refused} changes were refused");
    }
}
