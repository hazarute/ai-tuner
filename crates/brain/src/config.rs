//! Settings of the brain, read from a TOML file.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The directories the default paths are built from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Env {
    pub runtime_dir: Option<PathBuf>,
    pub data_home: Option<PathBuf>,
    pub config_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl Env {
    /// Reads the directories of the running process. Empty and relative
    /// values count as unset.
    pub fn from_process() -> Self {
        let dir = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        Self {
            runtime_dir: dir("XDG_RUNTIME_DIR"),
            data_home: dir("XDG_DATA_HOME"),
            config_home: dir("XDG_CONFIG_HOME"),
            home: dir("HOME"),
        }
    }

    fn data_home(&self) -> Option<PathBuf> {
        self.under_home(&self.data_home, ".local/share")
    }

    fn config_home(&self) -> Option<PathBuf> {
        self.under_home(&self.config_home, ".config")
    }

    fn under_home(&self, dir: &Option<PathBuf>, fallback: &str) -> Option<PathBuf> {
        dir.clone()
            .or_else(|| self.home.as_ref().map(|home| home.join(fallback)))
    }
}

/// Which language-model provider is asked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSelect {
    #[default]
    Openrouter,
    Groq,
}

/// Language of the explanations written for the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LangSelect {
    #[default]
    Tr,
    En,
}

/// Platform selection: `platform = "auto"` or `platform = "none"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformSelect {
    /// Use the integration of the operating system the brain runs on.
    #[default]
    Auto,
    /// Use no operating-system integration.
    None,
}

/// Why the configuration could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    /// Not valid TOML, an unknown key or a value of the wrong type. Holds
    /// where and why, but nothing the file says: an API key typed into it by
    /// mistake must not reach the log.
    #[error("invalid config: {0}")]
    Parse(String),
    #[error("invalid config: {field} must be greater than 0")]
    Zero { field: &'static str },
    #[error("invalid config: {field} must be between {min} and {max}")]
    OutOfRange {
        field: &'static str,
        min: u32,
        max: u32,
    },
    #[error("invalid config: monthly_budget_usd must be a number greater than 0")]
    Budget,
    /// A default path was needed but its directory is unknown.
    #[error("invalid config: {field} is not set and has no default in this environment")]
    NoDefault { field: &'static str },
}

/// Settings of the brain. Every field may be left out of the file. Unknown
/// keys are rejected, so a misspelt setting is not silently replaced by its
/// default.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrainConfig {
    pub provider: ProviderSelect,
    /// Empty until the user picks a model.
    pub model: String,
    pub language: LangSelect,
    /// Only calls with a known price count toward it.
    pub monthly_budget_usd: Option<f64>,
    pub max_calls_per_day: u32,
    pub max_invalid_answers: u32,
    /// Socket of the hardware daemon.
    pub hwd_socket: PathBuf,
    /// Socket of the brain. Empty before [`BrainConfig::load`] fills in
    /// `<runtime>/aituner/brain.sock`.
    pub socket: PathBuf,
    /// Directory of the history. Empty before [`BrainConfig::load`] fills in
    /// `<data>/aituner`.
    pub data_dir: PathBuf,
    pub idle_threshold_s: u64,
    pub heartbeat_interval_s: u64,
    pub baseline_minutes: u32,
    pub hwd_retry_s: u64,
    pub sleeping_retry_s: u64,
    pub no_key_retry_s: u64,
    pub budget_recheck_min: u64,
    pub no_connection_retry_min: u64,
    pub invalid_answer_retry_min: u64,
    pub monitor_interval_min: u64,
    /// Length of each run of the test that follows a change of a ceiling.
    pub co_recheck_minutes: u32,
    pub platform: PlatformSelect,
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            provider: ProviderSelect::Openrouter,
            model: String::new(),
            language: LangSelect::Tr,
            monthly_budget_usd: None,
            max_calls_per_day: 48,
            max_invalid_answers: 3,
            hwd_socket: PathBuf::from("/run/aituner/hwd.sock"),
            socket: PathBuf::new(),
            data_dir: PathBuf::new(),
            idle_threshold_s: 300,
            heartbeat_interval_s: 20,
            baseline_minutes: 1,
            hwd_retry_s: 30,
            sleeping_retry_s: 60,
            no_key_retry_s: 60,
            budget_recheck_min: 60,
            no_connection_retry_min: 5,
            invalid_answer_retry_min: 30,
            monitor_interval_min: 60,
            co_recheck_minutes: 10,
            platform: PlatformSelect::Auto,
        }
    }
}

/// The lengths `co_recheck_minutes` may have.
const CO_RECHECK_MINUTES: std::ops::RangeInclusive<u32> = 1..=120;

impl BrainConfig {
    /// Loads the file at `path`, which must exist. Without a path, loads
    /// `<config>/aituner/brain.toml`, or the defaults if there is no such
    /// file.
    pub fn load(path: Option<&Path>, env: &Env) -> Result<Self, ConfigError> {
        let text = match path {
            Some(path) => read(path)?,
            None => read_default(env)?,
        };
        let mut config: Self =
            toml::from_str(&text).map_err(|e| ConfigError::Parse(without_source(&e, &text)))?;
        config.fill_paths(env)?;
        config.validate()?;
        Ok(config)
    }

    fn fill_paths(&mut self, env: &Env) -> Result<(), ConfigError> {
        if self.socket.as_os_str().is_empty() {
            let runtime = env
                .runtime_dir
                .as_ref()
                .ok_or(ConfigError::NoDefault { field: "socket" })?;
            self.socket = runtime.join("aituner/brain.sock");
        }
        if self.data_dir.as_os_str().is_empty() {
            let data = env
                .data_home()
                .ok_or(ConfigError::NoDefault { field: "data_dir" })?;
            self.data_dir = data.join("aituner");
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let zero = [
            ("max_calls_per_day", self.max_calls_per_day == 0),
            ("max_invalid_answers", self.max_invalid_answers == 0),
            ("idle_threshold_s", self.idle_threshold_s == 0),
            ("heartbeat_interval_s", self.heartbeat_interval_s == 0),
            ("baseline_minutes", self.baseline_minutes == 0),
            ("hwd_retry_s", self.hwd_retry_s == 0),
            ("sleeping_retry_s", self.sleeping_retry_s == 0),
            ("no_key_retry_s", self.no_key_retry_s == 0),
            ("budget_recheck_min", self.budget_recheck_min == 0),
            ("no_connection_retry_min", self.no_connection_retry_min == 0),
            (
                "invalid_answer_retry_min",
                self.invalid_answer_retry_min == 0,
            ),
            ("monitor_interval_min", self.monitor_interval_min == 0),
        ];
        if let Some((field, _)) = zero.into_iter().find(|(_, is_zero)| *is_zero) {
            return Err(ConfigError::Zero { field });
        }
        if !CO_RECHECK_MINUTES.contains(&self.co_recheck_minutes) {
            return Err(ConfigError::OutOfRange {
                field: "co_recheck_minutes",
                min: *CO_RECHECK_MINUTES.start(),
                max: *CO_RECHECK_MINUTES.end(),
            });
        }
        match self.monthly_budget_usd {
            Some(budget) if !(budget.is_finite() && budget > 0.0) => Err(ConfigError::Budget),
            _ => Ok(()),
        }
    }
}

/// The position and the reason of `error`, found in `text`, without what the
/// file says there.
fn without_source(error: &toml::de::Error, text: &str) -> String {
    let reason = without_quotes(error.message());
    let Some(before) = error.span().and_then(|span| text.get(..span.start)) else {
        return reason;
    };
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|&c| c != '\n').count() + 1;
    format!("line {line}, column {column}: {reason}")
}

/// Hides what a message quotes. Only the part after its last ", expected "
/// comes from the settings themselves; everything quoted before that may come
/// from the file.
fn without_quotes(message: &str) -> String {
    let split = message.rfind(", expected ").unwrap_or(message.len());
    let (found, wanted) = message.split_at(split);
    let quote = |c| c == '`' || c == '"';
    match (found.find(quote), found.rfind(quote)) {
        (Some(first), Some(last)) => {
            let end = if first == last { "" } else { &found[last..] };
            format!("{}***{end}{wanted}", &found[..=first])
        }
        _ => message.to_owned(),
    }
}

fn read(path: &Path) -> Result<String, ConfigError> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// The text of the default config file; empty if there is none.
fn read_default(env: &Env) -> Result<String, ConfigError> {
    let Some(config_home) = env.config_home() else {
        return Ok(String::new());
    };
    match read(&config_home.join("aituner/brain.toml")) {
        Err(ConfigError::Read { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(String::new())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(root: &Path) -> Env {
        Env {
            runtime_dir: Some(root.join("run")),
            data_home: Some(root.join("data")),
            config_home: Some(root.join("config")),
            home: Some(root.join("home")),
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn load_text(text: &str) -> Result<BrainConfig, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brain.toml");
        write(&path, text);
        BrainConfig::load(Some(&path), &env(dir.path()))
    }

    #[test]
    fn config_defaults_from_injected_env() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let c = BrainConfig::load(None, &env(root)).unwrap();
        assert_eq!(
            c,
            BrainConfig {
                provider: ProviderSelect::Openrouter,
                model: String::new(),
                language: LangSelect::Tr,
                monthly_budget_usd: None,
                max_calls_per_day: 48,
                max_invalid_answers: 3,
                hwd_socket: "/run/aituner/hwd.sock".into(),
                socket: root.join("run/aituner/brain.sock"),
                data_dir: root.join("data/aituner"),
                idle_threshold_s: 300,
                heartbeat_interval_s: 20,
                baseline_minutes: 1,
                hwd_retry_s: 30,
                sleeping_retry_s: 60,
                no_key_retry_s: 60,
                budget_recheck_min: 60,
                no_connection_retry_min: 5,
                invalid_answer_retry_min: 30,
                monitor_interval_min: 60,
                co_recheck_minutes: 10,
                platform: PlatformSelect::Auto,
            }
        );
    }

    #[test]
    fn config_default_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("config/aituner/brain.toml"),
            "provider = \"groq\"\nmodel = \"m\"\nlanguage = \"en\"\nplatform = \"none\"\n\
             monthly_budget_usd = 2.5\nsocket = \"/s\"\ndata_dir = \"/d\"",
        );
        let c = BrainConfig::load(None, &env(dir.path())).unwrap();
        assert_eq!(c.provider, ProviderSelect::Groq);
        assert_eq!(c.model, "m");
        assert_eq!(c.language, LangSelect::En);
        assert_eq!(c.platform, PlatformSelect::None);
        assert_eq!(c.monthly_budget_usd, Some(2.5));
        assert_eq!(c.socket, PathBuf::from("/s"));
        assert_eq!(c.data_dir, PathBuf::from("/d"));
    }

    #[test]
    fn config_falls_back_to_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        write(
            &home.join(".config/aituner/brain.toml"),
            "model = \"from-home\"",
        );
        let env = Env {
            runtime_dir: Some(dir.path().join("run")),
            home: Some(home.clone()),
            ..Env::default()
        };
        let c = BrainConfig::load(None, &env).unwrap();
        assert_eq!(c.model, "from-home");
        assert_eq!(c.data_dir, home.join(".local/share/aituner"));
    }

    #[test]
    fn config_needs_directories_for_unset_paths() {
        let nothing = Env::default();
        assert!(matches!(
            BrainConfig::load(None, &nothing),
            Err(ConfigError::NoDefault { field: "socket" })
        ));
        let runtime_only = Env {
            runtime_dir: Some("/nonexistent/run".into()),
            ..Env::default()
        };
        assert!(matches!(
            BrainConfig::load(None, &runtime_only),
            Err(ConfigError::NoDefault { field: "data_dir" })
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brain.toml");
        write(&path, "socket = \"/s\"\ndata_dir = \"/d\"");
        assert!(BrainConfig::load(Some(&path), &nothing).is_ok());
    }

    #[test]
    fn config_explicit_path_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.toml");
        assert!(matches!(
            BrainConfig::load(Some(&missing), &env(dir.path())),
            Err(ConfigError::Read { .. })
        ));
    }

    #[test]
    fn config_rejects_zero_values() {
        for field in [
            "max_calls_per_day",
            "max_invalid_answers",
            "idle_threshold_s",
            "heartbeat_interval_s",
            "baseline_minutes",
            "hwd_retry_s",
            "sleeping_retry_s",
            "no_key_retry_s",
            "budget_recheck_min",
            "no_connection_retry_min",
            "invalid_answer_retry_min",
            "monitor_interval_min",
        ] {
            match load_text(&format!("{field} = 0")) {
                Err(ConfigError::Zero { field: named }) => assert_eq!(named, field),
                other => panic!("{field}: {other:?}"),
            }
        }
        for budget in ["0.0", "-1.0", "nan", "inf"] {
            assert!(
                matches!(
                    load_text(&format!("monthly_budget_usd = {budget}")),
                    Err(ConfigError::Budget)
                ),
                "{budget}"
            );
        }
    }

    #[test]
    fn co_recheck_minutes_has_a_range() {
        for minutes in [1, 10, 120] {
            let c = load_text(&format!("co_recheck_minutes = {minutes}")).unwrap();
            assert_eq!(c.co_recheck_minutes, minutes);
        }
        for minutes in [0, 121, 4_000_000_000_u32] {
            match load_text(&format!("co_recheck_minutes = {minutes}")) {
                Err(ConfigError::OutOfRange {
                    field: "co_recheck_minutes",
                    min: 1,
                    max: 120,
                }) => {}
                other => panic!("{minutes}: {other:?}"),
            }
        }
    }

    /// A key typed into the file by mistake must not reach the log.
    #[test]
    fn parse_errors_do_not_echo_the_file() {
        for text in [
            "model = \"m\"\ntest-key-not-real",
            "model = \"m\"\napi_key = test-key-not-real",
            "model = \"m\"\nmax_calls_per_day = \"test-key-not-real\"",
            "model = \"m\"\nprovider = \"test-key-not-real\"",
            "model = \"m\"\ntest-key-not-real = 1",
            "model = \"m\"\nmodel = \"test-key-not-real\"",
        ] {
            let error = load_text(text).unwrap_err();
            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains("test-key-not-real"), "{text:?}: {shown}");
            }
            let shown = error.to_string();
            assert!(shown.contains("line 2, column "), "{text:?}: {shown}");
        }
        // What was wanted is still told.
        let shown = load_text("max_calls_per_day = \"many\"")
            .unwrap_err()
            .to_string();
        assert!(shown.contains("expected u32"), "{shown}");
    }

    #[test]
    fn config_rejects_unknown_field() {
        assert!(matches!(
            load_text("max_calls_per_dya = 1"),
            Err(ConfigError::Parse(_))
        ));
    }
}
