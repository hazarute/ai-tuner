//! Low-level SMU and sensor access contract.

use std::time::Duration;

use crate::smu::SmuStatus;

/// Hardware SMU mailbox target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mailbox {
    Rsmu,
    Mp1,
}

/// CPU identification fields read from the platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuIdentity {
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
    pub model_name: String,
    pub cores: u32,
}

/// Raw power-management telemetry table snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmTable {
    pub version: u32,
    pub bytes: Vec<u8>,
}

/// Failure talking to the Ryzen SMU driver or sensor tree.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccessError {
    #[error("ryzen_smu driver or sensor not present: {0}")]
    NotPresent(String),
    #[error("i/o error: {0}")]
    Io(String),
    #[error("SMU command {cmd:#x} on {mailbox:?} failed with status {status:?}")]
    Status {
        mailbox: Mailbox,
        cmd: u32,
        status: SmuStatus,
    },
    #[error("malformed SMU data or command: {0}")]
    Malformed(String),
}

/// Hardware access backend (real sysfs driver or test fake).
pub trait Backend: Send {
    fn identity(&self) -> Result<CpuIdentity, AccessError>;
    fn codename(&self) -> Result<u32, AccessError>;
    fn command(
        &mut self,
        mailbox: Mailbox,
        cmd: u32,
        args: [u32; 6],
    ) -> Result<[u32; 6], AccessError>;
    fn pm_table(&mut self) -> Result<PmTable, AccessError>;
    /// Reads a 32-bit value from the SMN address space (read-only).
    fn smn_read(&mut self, addr: u32) -> Result<u32, AccessError>;
    fn tctl_c(&mut self) -> Result<f64, AccessError>;
    fn core_freq_mhz(&mut self, cpu: u32) -> Result<f64, AccessError>;
    fn pause(&mut self, d: Duration);
}
