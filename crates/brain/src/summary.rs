//! Statistics over telemetry samples.

use std::collections::BTreeMap;

use aituner_ai::MetricSummary;
use aituner_schema::MetricId;

/// One summary per metric, ordered by metric name.
///
/// p95 is the nearest-rank value: element `ceil(0.95 * n)` of the sorted
/// samples, counting from 1. Samples that are not finite are ignored, and a
/// metric without any finite sample is left out, so that every number in the
/// result survives a trip through JSON.
pub fn summarize(samples: &[(MetricId, f64)]) -> Vec<MetricSummary> {
    let mut by_metric: BTreeMap<&MetricId, Vec<f64>> = BTreeMap::new();
    for (metric, value) in samples {
        if value.is_finite() {
            by_metric.entry(metric).or_default().push(*value);
        }
    }
    by_metric
        .into_iter()
        .map(|(metric, mut values)| {
            values.sort_by(f64::total_cmp);
            let n = values.len();
            let (min, max) = (values[0], values[n - 1]);
            // Divide before adding, so that large values cannot overflow.
            let avg: f64 = values.iter().map(|v| v / n as f64).sum();
            MetricSummary {
                metric: metric.clone(),
                min,
                avg: avg.clamp(min, max),
                max,
                p95: values[(95 * n).div_ceil(100) - 1],
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> MetricId {
        MetricId::try_from(name).unwrap()
    }

    #[test]
    fn p95_nearest_rank() {
        // Out of order on purpose.
        let samples: Vec<_> = (1..=20).rev().map(|v| (id("x.b"), f64::from(v))).collect();
        let s = &summarize(&samples)[0];
        assert_eq!((s.min, s.max, s.p95), (1.0, 20.0, 19.0));
        assert!((s.avg - 10.5).abs() < 1e-9, "{}", s.avg);

        let one = &summarize(&[(id("x.b"), 7.0)])[0];
        assert_eq!((one.min, one.avg, one.max, one.p95), (7.0, 7.0, 7.0, 7.0));
    }

    #[test]
    fn metrics_are_ordered_by_name() {
        let out = summarize(&[(id("gpu.temp_c"), 1.0), (id("cpu.temp_c"), 2.0)]);
        let names: Vec<_> = out.iter().map(|s| s.metric.as_str()).collect();
        assert_eq!(names, ["cpu.temp_c", "gpu.temp_c"]);
        assert!(summarize(&[]).is_empty());
    }

    #[test]
    fn non_finite_samples_never_reach_a_summary() {
        let out = summarize(&[
            (id("x.a"), f64::NAN),
            (id("x.a"), f64::INFINITY),
            (id("x.a"), f64::NEG_INFINITY),
            (id("x.a"), f64::MAX),
            (id("x.a"), f64::MAX),
            (id("only.nan"), f64::NAN),
        ]);
        assert_eq!(out.len(), 1);
        let s = &out[0];
        assert_eq!(
            (s.min, s.avg, s.max, s.p95),
            (f64::MAX, f64::MAX, f64::MAX, f64::MAX)
        );
    }
}
