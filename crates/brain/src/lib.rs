//! The AI Tuner brain: a user service that tunes the hardware with a language
//! model.

pub mod bench;
pub mod clock;
pub mod config;
pub mod executor;
pub mod hwd_client;
pub mod idle_gate;
pub mod store;
pub mod summary;

pub use bench::{BenchError, BenchRun, CancelToken, Interrupt, LocalBench, Observation, TestBench};
pub use clock::{Clock, ManualClock, SystemClock};
pub use config::{BrainConfig, ConfigError, Env, LangSelect, PlatformSelect, ProviderSelect};
pub use executor::{
    Command, ExecConfig, ExecOutcome, Executor, ExecutorParts, ProviderLookup, ProviderSource,
    expand, watch_revert,
};
pub use hwd_client::{
    HelloInfo, HwdClient, HwdError, SOCKET_READ_TIMEOUT, SocketHwdClient, spawn_heartbeat,
};
pub use idle_gate::{ActivitySource, AwakeLock, IdleGate, IdleHold};
pub use store::{HistoryStore, MonthCost, PendingTrial, Session, StoreError};
pub use summary::summarize;
