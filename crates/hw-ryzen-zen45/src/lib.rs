//! AMD Ryzen Zen 4 / Zen 5 SMU access, command tables, physical core mapping, and test fakes.

pub mod access;
pub mod cores;
pub mod module;
pub mod smu;
pub mod table;

#[cfg(target_os = "linux")]
pub mod sysfs;

#[cfg(any(test, feature = "testing"))]
pub mod fake;

#[cfg(feature = "probe")]
pub mod probe;

pub use module::RyzenModule;
