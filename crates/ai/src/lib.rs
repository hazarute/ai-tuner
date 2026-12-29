//! Provider contract, prompts, tolerant reading of model answers, their checks
//! and the HTTP client shared by OpenAI-compatible providers.

pub mod ask;
pub mod check;
pub mod context;
pub mod extract;
pub mod floor;
pub mod known;
pub mod openai_compat;
pub mod parse;
pub mod prompt;
pub mod provider;
pub mod qualify;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use ask::{AskFailure, AskOutcome, CallFailure, CallRecord, MAX_CALLS_PER_ASK, ask};
pub use check::{
    BOOST_KNOBS, BoostGate, CONSULT_MINUTES, DecisionReview, Gates, PlanIssue, RejectReason,
    Rejected, SLOWDOWN_ALLOWANCE_PCT, accepted_slowdown, check_decision, check_plan,
    check_plan_with_cores, core_count, cores_of, is_boost_knob, raises_boost,
};
pub use context::{
    ConsultContext, ConsultReason, CoreBusy, DeferredIdleTest, Difference, EventBrief,
    FinishedLoad, IdleTrialReturns, KeptGain, KernelErrorBrief, LoadGain, Measured, MetricSummary,
    NoDifference, NotOnRecord, NotRunReason, ObservationBrief, ObservationKind, PassedLoads,
    PlanContext, Stopped, TrialOutcome, TrialRecord, WaitingTrialReturns, WindowBrief,
    WindowSummary,
};
pub use extract::{MAX_ANSWER_BYTES, extract_json_object};
pub use floor::{CO_ALL_CORE_MINUTES, CO_CORE_LOADS, CoreLoad};
pub use known::{Known, measured_factory};
pub use parse::{AnswerError, parse_decision, parse_plan};
pub use prompt::{Lang, consult_messages, plan_messages, system_prompt};
pub use provider::{
    AiError, BoxFuture, ChatMessage, Completion, CompletionRequest, Provider, Purpose, Role, Usage,
};
pub use qualify::{QualificationReport, ScenarioResult, max_exam_calls, qualify};
