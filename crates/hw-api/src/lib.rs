//! Contract every hardware module (real or simulated) implements.

use aituner_schema::{KnobId, KnobSpec, Sample, ThermalLimit};

/// Error returned by a hardware module.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HwError {
    /// The module does not expose this knob.
    #[error("unknown knob {0}")]
    UnknownKnob(KnobId),
    /// The module runs in read-only (unsupported) mode.
    #[error("module is not writable")]
    NotWritable,
    /// An I/O error while talking to the driver.
    #[error("i/o error: {0}")]
    Io(String),
    /// The device or driver reported an error.
    #[error("device error: {0}")]
    Device(String),
    /// The device or driver is temporarily not ready.
    #[error("device not ready: {0}")]
    NotReady(String),
    /// The device reported a value different from the requested write.
    #[error("readback mismatch: wrote {wrote}, read {read}")]
    ReadbackMismatch { wrote: i32, read: i32 },
}

/// One piece of tunable hardware, e.g. a CPU or a GPU.
pub trait HwModule: Send {
    /// Short module name, e.g. `sim-cpu`.
    fn name(&self) -> &str;
    /// Identifier of the concrete hardware this module drives.
    fn hardware_id(&self) -> String;
    /// Whether this module drives real hardware (rather than a simulator or test fake).
    fn real_hardware(&self) -> bool {
        true
    }
    /// Whether knobs can be written. When false, `knobs()` is empty.
    fn writable(&self) -> bool;
    /// Knobs this module exposes.
    fn knobs(&self) -> Vec<KnobSpec>;
    /// Reads the value the hardware currently holds.
    fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError>;
    /// Writes a value to the hardware.
    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError>;
    /// Reads current telemetry. Values are always finite.
    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError>;
    /// Temperature limits for this module's metrics.
    fn thermal_limits(&self) -> Vec<ThermalLimit>;
}
