//! Contract every hardware module (real or simulated) implements.

use std::collections::BTreeMap;

use aituner_schema::{KnobId, KnobSpec, Rejection, Sample, ThermalLimit};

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

/// Why a set of values cannot be put on the hardware.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckError {
    #[error("knob {knob} rejected: {rejection:?}")]
    Refused { knob: KnobId, rejection: Rejection },
    #[error(transparent)]
    Hardware(#[from] HwError),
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
    /// Judges `next` as a whole, before any of it is written. `base` is the set
    /// the change starts from. `factory` may also name knobs that are not
    /// offered. A knob missing from a set holds what the hardware holds now.
    /// Never writes.
    ///
    /// When saved values are refused, the daemon puts the module's slowed
    /// cooling knobs (`factory_on_overheat`) back to factory and writes the
    /// rest as saved. A module without such knobs would therefore have its
    /// refused values written, so it needs more than this method.
    fn check_values(
        &self,
        factory: &BTreeMap<KnobId, i32>,
        base: &BTreeMap<KnobId, i32>,
        next: &BTreeMap<KnobId, i32>,
    ) -> Result<(), CheckError> {
        let _ = (factory, base, next);
        Ok(())
    }
    /// Reads current telemetry. Values are always finite.
    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError>;
    /// Temperature limits for this module's metrics.
    fn thermal_limits(&self) -> Vec<ThermalLimit>;
}
