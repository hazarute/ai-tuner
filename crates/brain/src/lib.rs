//! The AI Tuner brain: a user service that tunes the hardware with a language
//! model.

pub mod bench;
pub mod clock;
pub mod config;
pub mod executor;
pub mod hwd_client;
pub mod idle_gate;
pub mod pace;
pub mod platform_registry;
pub mod provider_registry;
pub mod server;
pub mod store;
pub mod summary;

pub use bench::{
    BenchError, BenchRun, CancelToken, Interrupt, LoadCrash, LocalBench, Observation, TestBench,
};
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
pub use pace::{PACE_TABLE, PaceRow, PaceSetting, USE_TABLE, UseRow, wait_minutes};
pub use platform_registry::{
    BrainPlatform, Connect, KEYRING_TIMEOUT, LazySecretStore, Prompts, TimedSecretStore,
    platform_for, secret_store_for,
};
pub use provider_registry::{account, provider_source};
pub use server::{
    BoundSocket, BrainControl, Claim, InstanceLock, MAX_LINE_BYTES, SHUTDOWN_DEADLINE, Service,
    bind, claim, run_service, serve, with_heartbeat,
};
pub use store::{
    AllCoreReading, FinishedRun, FinishedRuns, Gain, GainReading, GainReadings, GainState,
    GainTrouble, HalfReference, HistoryStore, KnobValues, LimitAttempt, LoadDeaths, LoadMark,
    MonthCost, NotRun, OwedStepBack, PendingTrial, Progress, Qualification, ReferenceRun, Repeats,
    RetestHold, RetestTrouble, Returns, SeenCo, Session, SpeedReference, SpeedState, SpeedStop,
    StepBackTarget, StoreError, TimeOn, TrialReadings, TriedCo, UnsavedCall, Untried, Verdict,
};
pub use summary::summarize;
