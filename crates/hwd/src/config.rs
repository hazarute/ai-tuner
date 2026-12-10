//! Daemon configuration, read from a TOML file.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(feature = "sim")]
use aituner_hw_sim::SimConfig;
use serde::Deserialize;

/// Config file read when no path is given on the command line.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/aituner/hwd.toml";

/// Why the configuration could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("cannot read config file {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    /// The file is not valid TOML, has an unknown key or a value of the
    /// wrong type.
    #[error("invalid config: {0}")]
    Parse(#[from] toml::de::Error),
    /// A setting that must be positive is zero.
    #[error("invalid config: {field} must be greater than 0")]
    Zero { field: &'static str },
}

/// Settings of the hardware daemon. Every field may be left out of the file;
/// a missing field takes its default value. Unknown top-level keys are
/// rejected, so a misspelt top-level setting is not silently replaced by its
/// default. Keys inside `[hardware.sim]` are not checked this way.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HwdConfig {
    /// Path of the local control socket.
    pub socket_path: PathBuf,
    /// Directory holding the persistent state files.
    pub state_dir: PathBuf,
    /// Directory holding runtime state files (such as `boot.json`).
    pub runtime_dir: PathBuf,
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
    /// Which operating-system integration to use.
    pub platform: PlatformSelect,
    /// Seconds the hardware watchdog waits before it resets a hung computer.
    pub watchdog_timeout_s: u64,
}

impl Default for HwdConfig {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from("/run/aituner/hwd.sock"),
            state_dir: PathBuf::from("/var/lib/aituner"),
            runtime_dir: PathBuf::from("/run/aituner"),
            socket_mode: 0o660,
            heartbeat_timeout_s: 90,
            thermal_poll_s: 1,
            boot_loop_window_s: 600,
            max_line_bytes: 65536,
            hardware: HardwareSelect::Auto,
            platform: PlatformSelect::Auto,
            watchdog_timeout_s: 30,
        }
    }
}

impl HwdConfig {
    /// Loads the config file at `path`, which must exist. Without a path,
    /// loads [`DEFAULT_CONFIG_PATH`] as [`HwdConfig::load_or_default`] does.
    pub fn load(path: Option<&Path>) -> Result<HwdConfig, ConfigError> {
        match path {
            Some(path) => Self::parse(&read(path)?),
            None => Self::load_or_default(Path::new(DEFAULT_CONFIG_PATH)),
        }
    }

    /// Loads the config file at `path`, or the defaults if no file exists
    /// there. A file that exists but cannot be read or is invalid is an
    /// error.
    pub fn load_or_default(path: &Path) -> Result<HwdConfig, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(HwdConfig::default()),
            Err(source) => Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Parses and validates the text of a config file.
    pub fn parse(text: &str) -> Result<HwdConfig, ConfigError> {
        let cfg: HwdConfig = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Checks the settings that must be positive.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let zero = [
            ("heartbeat_timeout_s", self.heartbeat_timeout_s == 0),
            ("thermal_poll_s", self.thermal_poll_s == 0),
            ("boot_loop_window_s", self.boot_loop_window_s == 0),
            ("max_line_bytes", self.max_line_bytes == 0),
            ("watchdog_timeout_s", self.watchdog_timeout_s == 0),
        ];
        match zero.into_iter().find(|(_, is_zero)| *is_zero) {
            Some((field, _)) => Err(ConfigError::Zero { field }),
            None => Ok(()),
        }
    }
}

fn read(path: &Path) -> Result<String, ConfigError> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })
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

/// Platform selection: `platform = "auto"` or `platform = "none"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformSelect {
    /// Use the integration of the operating system hwd runs on.
    #[default]
    Auto,
    /// Use no operating-system integration: nothing is run or read.
    None,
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
        assert_eq!(c.runtime_dir, PathBuf::from("/run/aituner"));
        assert_eq!(c.socket_mode, 0o660);
        assert_eq!(c.heartbeat_timeout_s, 90);
        assert_eq!(c.thermal_poll_s, 1);
        assert_eq!(c.boot_loop_window_s, 600);
        assert_eq!(c.max_line_bytes, 65536);
        assert_eq!(c.hardware, HardwareSelect::Auto);
    }

    #[test]
    fn config_platform_parses() {
        let c: HwdConfig = toml::from_str("platform = \"none\"\nwatchdog_timeout_s = 12").unwrap();
        assert_eq!(c.platform, PlatformSelect::None);
        assert_eq!(c.watchdog_timeout_s, 12);
        let c: HwdConfig = toml::from_str("platform = \"auto\"").unwrap();
        assert_eq!(c.platform, PlatformSelect::Auto);
        let d = HwdConfig::default();
        assert_eq!(d.platform, PlatformSelect::Auto);
        assert_eq!(d.watchdog_timeout_s, 30);
        assert!(toml::from_str::<HwdConfig>("platform = \"windows\"").is_err());
    }

    #[test]
    fn config_rejects_zero_watchdog_timeout() {
        assert!(matches!(
            HwdConfig::parse("watchdog_timeout_s = 0"),
            Err(ConfigError::Zero {
                field: "watchdog_timeout_s"
            })
        ));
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

    #[test]
    fn config_rejects_unknown_keys() {
        let err = HwdConfig::parse("socket_pth = \"/tmp/x.sock\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)), "{err:?}");
        assert!(err.to_string().contains("socket_pth"), "{err}");
    }

    #[test]
    fn config_rejects_zero_values() {
        for field in [
            "heartbeat_timeout_s",
            "thermal_poll_s",
            "boot_loop_window_s",
            "max_line_bytes",
        ] {
            let err = HwdConfig::parse(&format!("{field} = 0\n")).unwrap_err();
            assert!(
                matches!(err, ConfigError::Zero { field: f } if f == field),
                "{field}: {err:?}"
            );
            assert!(err.to_string().contains(field), "{err}");
        }
        assert_eq!(
            HwdConfig::parse("thermal_poll_s = 2\n")
                .unwrap()
                .thermal_poll_s,
            2
        );
    }

    #[test]
    fn config_load_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hwd.toml");
        std::fs::write(&path, "heartbeat_timeout_s = 30\n").unwrap();
        let c = HwdConfig::load(Some(&path)).unwrap();
        assert_eq!(c.heartbeat_timeout_s, 30);
    }

    #[test]
    fn config_load_explicit_missing_path_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.toml");
        let err = HwdConfig::load(Some(&path)).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }), "{err:?}");
        assert!(err.to_string().contains("missing.toml"), "{err}");
    }

    #[test]
    fn config_implicit_path_falls_back_only_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        assert_eq!(
            HwdConfig::load_or_default(&missing).unwrap(),
            HwdConfig::default()
        );
        // Present but unreadable as a file: not a reason to use defaults.
        let err = HwdConfig::load_or_default(dir.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }), "{err:?}");
        // Present and invalid: an error too.
        let bad = dir.path().join("bad.toml");
        std::fs::write(&bad, "thermal_poll_s = 0\n").unwrap();
        assert!(HwdConfig::load_or_default(&bad).is_err());
    }

    #[test]
    fn config_default_path() {
        assert_eq!(DEFAULT_CONFIG_PATH, "/etc/aituner/hwd.toml");
    }
}
