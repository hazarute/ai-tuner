//! Telemetry samples and thermal limits.

use serde::{Deserialize, Serialize};

use crate::ids::MetricId;

/// One measured value of a metric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub metric: MetricId,
    pub value: f64,
}

/// Maximum allowed temperature, in degrees Celsius, for a metric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThermalLimit {
    pub metric: MetricId,
    pub max_c: f64,
}
