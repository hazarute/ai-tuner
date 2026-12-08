//! The AI Tuner brain: a user service that tunes the hardware with a language
//! model.

pub mod clock;
pub mod config;
pub mod hwd_client;
pub mod store;

pub use clock::{Clock, ManualClock, SystemClock};
pub use config::{BrainConfig, ConfigError, Env, LangSelect, PlatformSelect, ProviderSelect};
pub use hwd_client::{
    HelloInfo, HwdClient, HwdError, SOCKET_READ_TIMEOUT, SocketHwdClient, spawn_heartbeat,
};
pub use store::{HistoryStore, MonthCost, PendingTrial, Session, StoreError};
