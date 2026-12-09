//! The contract a language-model provider implements.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A boxed future, so [`Provider`] can be used as a trait object.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Author of a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
}

/// What a call is made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Plan,
    Decision,
    Qualification,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionRequest {
    pub purpose: Purpose,
    pub messages: Vec<ChatMessage>,
}

/// Tokens used by one call. `cost_usd` is `None` when the provider does not
/// report a price.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub cost_usd: Option<f64>,
}

/// A model answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub text: String,
    pub usage: Usage,
    pub model: String,
}

/// Why a provider call produced no answer. No variant may carry the API key.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum AiError {
    /// The connection could not be opened at all: the provider never saw the
    /// request.
    #[error("the provider is unreachable: {0}")]
    Unreachable(String),
    /// The request may have reached the provider, but no complete answer came
    /// back in time. It counts as a call, because it may have been charged.
    #[error("the provider did not finish answering: {0}")]
    Timeout(String),
    #[error("the provider refused the API key")]
    Auth,
    #[error("the provider is rate limiting requests")]
    RateLimited,
    #[error("the provider answered HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("unusable provider response: {0}")]
    BadResponse(String),
    /// A complete answer arrived with nothing to use in it. The call was paid
    /// for, so what it used is kept.
    #[error("the answer has no content")]
    EmptyAnswer { usage: Usage, model: String },
}

impl AiError {
    /// What a failed call used up, when the provider reported it.
    pub fn paid(&self) -> Option<(Usage, &str)> {
        match self {
            Self::EmptyAnswer { usage, model } => Some((*usage, model)),
            _ => None,
        }
    }
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &str;

    fn complete<'a>(
        &'a self,
        req: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, AiError>>;
}
