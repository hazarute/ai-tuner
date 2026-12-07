//! Daemon configuration, read from a TOML file.

use std::path::PathBuf;

#[cfg(feature = "sim")]
use aituner_hw_sim::SimConfig;
use serde::Deserialize;

/// Settings of the hardware daemon. Every field may be left out of the file;
/// a missing field takes its default value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct HwdConfig {
    /// Path of the local control socket.
    pub socket_path: PathBuf,
    /// Directory holding the persistent state files.
    pub state_dir: PathBuf,
    /// Permission bits of the socket file.
    pub socket_mode: u32,
    /// Seconds without a heartbeat after which a candidate is taken back.
    pub heartbeat_timeout_s: u64,
    /// Seconds between temperature checks.
    pub thermal_poll_s: u64,
    /// Seconds a newly applied last-known-good setting must survive before
    /// it counts as stable for the boot-loop guard.
    pub boot_loop_window_s: u64,
    /// Longest accepted request line on the socket, in bytes.
    pub max_line_bytes: usize,
    /// Which hardware modules to load.
    pub hardware: HardwareSelect,
}

impl Default for HwdConfig {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from("/run/aituner/hwd.sock"),
            state_dir: PathBuf::from("/var/lib/aituner"),
            socket_mode: 0o660,
            heartbeat_timeout_s: 90,
            thermal_poll_s: 1,
            boot_loop_window_s: 600,
            max_line_bytes: 65536,
            hardware: HardwareSelect::Auto,
        }
    }
}

/// Hardware selection. In TOML either `hardware = "auto"` or a
/// `[hardware.sim]` table holding the simulator settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareSelect {
    /// Detect the real hardware.
    #[default]
    Auto,
    /// Use the simulator instead of real hardware. Only present when the
    /// crate is built with the `sim` feature.
    #[cfg(feature = "sim")]
    Sim(SimConfig),
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn config_defaults() {
        let c = HwdConfig::default();
        assert_eq!(c.socket_path, PathBuf::from("/run/aituner/hwd.sock"));
        assert_eq!(c.state_dir, PathBuf::from("/var/lib/aituner"));
        assert_eq!(c.socket_mode, 0o660);
        assert_eq!(c.heartbeat_timeout_s, 90);
        assert_eq!(c.thermal_poll_s, 1);
        assert_eq!(c.boot_loop_window_s, 600);
        assert_eq!(c.max_line_bytes, 65536);
        assert_eq!(c.hardware, HardwareSelect::Auto);
    }

    #[test]
    fn config_empty_toml_is_default() {
        let c: HwdConfig = toml::from_str("").unwrap();
        assert_eq!(c, HwdConfig::default());
    }

    #[test]
    fn config_toml_auto() {
        let c: HwdConfig = toml::from_str(
            r#"
socket_path = "/tmp/x/hwd.sock"
state_dir = "/tmp/x/state"
socket_mode = 0o600
heartbeat_timeout_s = 30
hardware = "auto"
"#,
        )
        .unwrap();
        assert_eq!(c.socket_path, PathBuf::from("/tmp/x/hwd.sock"));
        assert_eq!(c.state_dir, PathBuf::from("/tmp/x/state"));
        assert_eq!(c.socket_mode, 0o600);
        assert_eq!(c.heartbeat_timeout_s, 30);
        assert_eq!(c.thermal_poll_s, 1);
        assert_eq!(c.hardware, HardwareSelect::Auto);
    }

    #[cfg(feature = "sim")]
    #[test]
    fn config_toml_sim_table() {
        use aituner_hw_sim::SimConfig;

        let c: HwdConfig = toml::from_str(
            r#"
state_dir = "/tmp/x/state"

[hardware.sim]
cpu_cores = 4
gpu = false
"#,
        )
        .unwrap();
        assert_eq!(
            c.hardware,
            HardwareSelect::Sim(SimConfig {
                cpu_cores: 4,
                gpu: false,
                ..SimConfig::default()
            })
        );

        let c: HwdConfig = toml::from_str("[hardware.sim]\n").unwrap();
        assert_eq!(c.hardware, HardwareSelect::Sim(SimConfig::default()));
    }

    #[test]
    fn config_rejects_unknown_hardware() {
        assert!(toml::from_str::<HwdConfig>(r#"hardware = "magic""#).is_err());
    }
}
