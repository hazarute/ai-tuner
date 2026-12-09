//! Asking a provider, and asking once more when the answer is unusable.

use serde::{Deserialize, Serialize};

use crate::parse::AnswerError;
use crate::provider::{AiError, ChatMessage, CompletionRequest, Provider, Purpose, Role, Usage};

/// Most of a rejected answer that is sent back with the reason, in bytes. The
/// reason is what the model needs; the rest would be paid for as input again
/// and stored a second time.
pub const ECHO_BYTES: usize = 4 * 1024;
/// The most calls one [`ask`] makes: the question and, when the answer cannot
/// be used, one more with the reason.
pub const MAX_CALLS_PER_ASK: u32 = 2;

/// One provider call, as it will be stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallRecord {
    pub purpose: Purpose,
    /// The messages this call sent.
    pub request: Vec<ChatMessage>,
    /// The answer text, or the provider error.
    pub response: Result<String, String>,
    pub usage: Option<Usage>,
    pub model: Option<String>,
    /// How the call failed; `None` when an answer came back.
    pub failure: Option<CallFailure>,
}

/// The kind of a provider error, kept apart from its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CallFailure {
    /// The connection never opened; the provider saw nothing.
    Unreachable,
    /// The request may have been taken and charged, but no complete answer
    /// arrived.
    Timeout,
    RateLimited,
    Auth,
    Http {
        status: u16,
    },
    BadResponse,
}

impl From<&AiError> for CallFailure {
    fn from(error: &AiError) -> Self {
        match error {
            AiError::Unreachable(_) => Self::Unreachable,
            AiError::Timeout(_) => Self::Timeout,
            AiError::RateLimited => Self::RateLimited,
            AiError::Auth => Self::Auth,
            AiError::Http { status, .. } => Self::Http { status: *status },
            AiError::BadResponse(_) | AiError::EmptyAnswer { .. } => Self::BadResponse,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AskFailure {
    Provider(AiError),
    Answer(AnswerError),
}

/// Result of [`ask`] together with every call it made.
#[derive(Debug, Clone, PartialEq)]
pub struct AskOutcome<T> {
    pub result: Result<T, AskFailure>,
    pub calls: Vec<CallRecord>,
}

/// Sends `messages` and parses the answer. An answer `parse` refuses is sent
/// back once with the reason; a provider error is never retried here.
pub async fn ask<T>(
    provider: &dyn Provider,
    purpose: Purpose,
    messages: Vec<ChatMessage>,
    parse: &(dyn Fn(&str) -> Result<T, AnswerError> + Send + Sync),
) -> AskOutcome<T> {
    let mut request = CompletionRequest { purpose, messages };
    let mut calls = Vec::new();
    let mut asked_again = false;
    let result = loop {
        let answer = match call(provider, &request, &mut calls).await {
            Ok(answer) => answer,
            Err(error) => break Err(AskFailure::Provider(error)),
        };
        match parse(&answer) {
            Ok(value) => break Ok(value),
            Err(error) if asked_again => break Err(AskFailure::Answer(error)),
            Err(error) => {
                request.messages.push(ChatMessage {
                    role: Role::Assistant,
                    content: echo(&answer),
                });
                request.messages.push(ChatMessage {
                    role: Role::User,
                    content: ask_again_text(&error),
                });
                asked_again = true;
            }
        }
    };
    AskOutcome { result, calls }
}

/// Makes one provider call and records it.
async fn call(
    provider: &dyn Provider,
    request: &CompletionRequest,
    calls: &mut Vec<CallRecord>,
) -> Result<String, AiError> {
    let outcome = provider.complete(request).await;
    let (response, usage, model) = match &outcome {
        Ok(done) => (
            Ok(done.text.clone()),
            Some(done.usage),
            Some(done.model.clone()),
        ),
        Err(error) => {
            let paid = error.paid();
            (
                Err(error.to_string()),
                paid.map(|(usage, _)| usage),
                paid.map(|(_, model)| model.to_owned()),
            )
        }
    };
    calls.push(CallRecord {
        purpose: request.purpose,
        request: request.messages.clone(),
        response,
        usage,
        model,
        failure: outcome.as_ref().err().map(CallFailure::from),
    });
    outcome.map(|done| done.text)
}

/// The part of a rejected answer that goes back to the model.
fn echo(answer: &str) -> String {
    if answer.len() <= ECHO_BYTES {
        return answer.to_owned();
    }
    let mut end = ECHO_BYTES;
    while !answer.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [cut: the answer was longer]", &answer[..end])
}

fn ask_again_text(error: &AnswerError) -> String {
    // The description is a full sentence; the template supplies the period.
    let reason = error.describe();
    let reason = reason.trim_end_matches('.');
    format!("Your answer could not be used: {reason}. Reply with only the JSON object.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::check_plan;
    use crate::parse::{parse_decision, parse_plan};
    use crate::testing::FakeProvider;
    use aituner_schema::{Goal, TestMode};

    const GOOD: &str = r#"{"schema":"aituner.decision/1","explain":"ok"}"#;

    fn messages() -> Vec<ChatMessage> {
        vec![ChatMessage {
            role: Role::User,
            content: "decide".into(),
        }]
    }

    fn text(s: &str) -> Result<String, AiError> {
        Ok(s.to_string())
    }

    #[tokio::test]
    async fn reask_once_then_give_up() {
        let provider = FakeProvider::scripted(vec![text("nope"), text("still no"), text(GOOD)]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert_eq!(outcome.result, Err(AskFailure::Answer(AnswerError::NoJson)));
        assert_eq!(outcome.calls.len(), MAX_CALLS_PER_ASK as usize);

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].purpose, Purpose::Decision);
        let sent = &requests[1].messages;
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1].role, Role::Assistant);
        assert_eq!(sent[1].content, "nope");
        assert_eq!(sent[2].role, Role::User);
        assert!(
            sent[2]
                .content
                .starts_with("Your answer could not be used:")
        );
        assert_eq!(
            sent[2].content,
            "Your answer could not be used: The answer contained no JSON object. \
             Reply with only the JSON object."
        );
        assert_eq!(outcome.calls[0].request, messages());
        assert_eq!(&outcome.calls[1].request, sent);
        assert_eq!(outcome.calls[1].response, Ok("still no".to_string()));
    }

    #[tokio::test]
    async fn reask_then_success() {
        let provider = FakeProvider::scripted(vec![text("nope"), text(GOOD)]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert_eq!(outcome.result.unwrap().explain, "ok");
        assert_eq!(outcome.calls.len(), 2);
        let first = &outcome.calls[0];
        assert_eq!(first.purpose, Purpose::Decision);
        assert_eq!(first.model.as_deref(), Some("fake-model"));
        assert_eq!(first.usage.unwrap().cost_usd, Some(0.001));
    }

    #[tokio::test]
    async fn good_first_answer_is_asked_once() {
        let provider = FakeProvider::scripted(vec![text(GOOD)]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.calls.len(), 1);
    }

    #[tokio::test]
    async fn provider_error_not_reasked() {
        let provider = FakeProvider::scripted(vec![Err(AiError::Auth), text(GOOD)]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert_eq!(outcome.result, Err(AskFailure::Provider(AiError::Auth)));
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(
            outcome.calls,
            vec![CallRecord {
                purpose: Purpose::Decision,
                request: messages(),
                response: Err(AiError::Auth.to_string()),
                usage: None,
                model: None,
                failure: Some(CallFailure::Auth),
            }]
        );
    }

    #[tokio::test]
    async fn every_provider_error_is_recorded_with_its_kind() {
        let http = AiError::Http {
            status: 503,
            body: "busy".into(),
        };
        for (error, kind) in [
            (
                AiError::Unreachable("down".into()),
                CallFailure::Unreachable,
            ),
            (AiError::Timeout("slow".into()), CallFailure::Timeout),
            (AiError::RateLimited, CallFailure::RateLimited),
            (AiError::Auth, CallFailure::Auth),
            (http, CallFailure::Http { status: 503 }),
            (AiError::BadResponse("x".into()), CallFailure::BadResponse),
        ] {
            let provider = FakeProvider::scripted(vec![Err(error)]);
            let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
            assert_eq!(outcome.calls[0].failure, Some(kind));
        }
        let provider = FakeProvider::scripted(vec![text(GOOD)]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert_eq!(outcome.calls[0].failure, None);
    }

    #[tokio::test]
    async fn long_rejected_answer_is_cut_in_the_reask() {
        let long = format!("{}é", "x".repeat(ECHO_BYTES * 3));
        let provider = FakeProvider::scripted(vec![text(&long), text(GOOD)]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert!(outcome.result.is_ok());
        let echoed = &provider.requests()[1].messages[1].content;
        assert!(echoed.len() <= ECHO_BYTES + 64, "{}", echoed.len());
        assert!(echoed.starts_with("xxxx"));
        // The record of the first call keeps the whole answer.
        assert_eq!(outcome.calls[0].response, Ok(long));
        // The stored second request holds the cut echo, not the whole answer.
        assert_eq!(&outcome.calls[1].request[1].content, echoed);
    }

    #[tokio::test]
    async fn short_rejected_answer_is_echoed_whole() {
        let provider = FakeProvider::scripted(vec![text("nope"), text(GOOD)]);
        ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert_eq!(provider.requests()[1].messages[1].content, "nope");
    }

    #[tokio::test]
    async fn empty_answer_keeps_what_the_call_used() {
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 7,
            cost_usd: Some(0.02),
        };
        let error = AiError::EmptyAnswer {
            usage,
            model: "served".into(),
        };
        let provider = FakeProvider::scripted(vec![Err(error.clone())]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert_eq!(outcome.result, Err(AskFailure::Provider(error)));
        let record = &outcome.calls[0];
        assert_eq!(record.usage, Some(usage));
        assert_eq!(record.model.as_deref(), Some("served"));
        assert_eq!(record.failure, Some(CallFailure::BadResponse));
    }

    #[tokio::test]
    async fn provider_error_on_second_call_keeps_both_records() {
        let provider = FakeProvider::scripted(vec![text("nope"), Err(AiError::RateLimited)]);
        let outcome = ask(&provider, Purpose::Decision, messages(), &parse_decision).await;
        assert_eq!(
            outcome.result,
            Err(AskFailure::Provider(AiError::RateLimited))
        );
        assert_eq!(outcome.calls.len(), 2);
        assert!(outcome.calls[0].usage.is_some());
        assert!(outcome.calls[1].usage.is_none());
    }

    #[tokio::test]
    async fn closure_parser_carries_plan_issues() {
        let plan = r#"{"schema":"aituner.plan/1","goal":"cool_quiet","phases":[{"id":"a",
            "knobs":["cpu.co.core0"],"consult":{"after_minutes":1},
            "test":{"mode":"idle_only","patterns":[{"kind":"idle","minutes":1}]}}]}"#;
        let provider = FakeProvider::scripted(vec![text(plan), text(plan)]);
        let parse = |answer: &str| {
            let plan = parse_plan(answer)?;
            check_plan(&plan, &[], Goal::CoolQuiet, TestMode::IdleOnly).map_err(|issues| {
                AnswerError::Invalid {
                    message: issues
                        .iter()
                        .map(|i| i.describe())
                        .collect::<Vec<_>>()
                        .join(" "),
                }
            })?;
            Ok(plan)
        };
        let outcome = ask(&provider, Purpose::Plan, messages(), &parse).await;
        assert!(matches!(
            outcome.result,
            Err(AskFailure::Answer(AnswerError::Invalid { .. }))
        ));
        let reask = provider.requests()[1]
            .messages
            .last()
            .unwrap()
            .content
            .clone();
        assert!(reask.contains("after_minutes"), "{reask}");
        assert!(!reask.contains(".."), "{reask}");
    }

    /// The executor runs on a multi-threaded runtime.
    #[test]
    fn ask_future_is_send() {
        fn send<F: Send>(_: F) {}
        let provider = FakeProvider::scripted(Vec::new());
        send(ask(
            &provider,
            Purpose::Decision,
            messages(),
            &parse_decision,
        ));
    }
}
