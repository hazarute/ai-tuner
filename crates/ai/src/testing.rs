//! A provider that answers from a script, for tests.

use std::collections::VecDeque;
use std::sync::Mutex;

use crate::provider::{AiError, BoxFuture, Completion, CompletionRequest, Provider, Usage};

type Responder = Box<dyn Fn(&CompletionRequest) -> Result<String, AiError> + Send + Sync>;

/// Answers without any network and remembers what it was asked.
pub struct FakeProvider {
    responder: Responder,
    requests: Mutex<Vec<CompletionRequest>>,
    cost_usd: Option<f64>,
}

impl FakeProvider {
    /// Gives the answers in order, then fails every further call.
    pub fn scripted(answers: Vec<Result<String, AiError>>) -> Self {
        let script = Mutex::new(VecDeque::from(answers));
        Self::responder(move |_| {
            script
                .lock()
                .expect("script lock")
                .pop_front()
                .unwrap_or_else(|| Err(AiError::BadResponse("no scripted answer left".into())))
        })
    }

    /// Computes each answer from the request.
    pub fn responder(
        responder: impl Fn(&CompletionRequest) -> Result<String, AiError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            responder: Box::new(responder),
            requests: Mutex::new(Vec::new()),
            cost_usd: Some(0.001),
        }
    }

    /// Changes the reported cost; `None` means unknown.
    pub fn with_cost(mut self, cost_usd: Option<f64>) -> Self {
        self.cost_usd = cost_usd;
        self
    }

    /// Every request received so far, oldest first.
    pub fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().expect("request lock").clone()
    }
}

impl Provider for FakeProvider {
    fn name(&self) -> &str {
        "fake"
    }

    fn complete<'a>(
        &'a self,
        req: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, AiError>> {
        Box::pin(async move {
            self.requests
                .lock()
                .expect("request lock")
                .push(req.clone());
            let text = (self.responder)(req)?;
            Ok(Completion {
                text,
                usage: Usage {
                    prompt_tokens: 10,
                    completion_tokens: 20,
                    cost_usd: self.cost_usd,
                },
                model: "fake-model".into(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Purpose;

    fn request() -> CompletionRequest {
        CompletionRequest {
            purpose: Purpose::Plan,
            messages: Vec::new(),
        }
    }

    #[tokio::test]
    async fn scripted_answers_in_order_then_fails() {
        let provider = FakeProvider::scripted(vec![Ok("a".into()), Err(AiError::Auth)]);
        let first = provider.complete(&request()).await.unwrap();
        assert_eq!(first.text, "a");
        assert_eq!(
            first.usage,
            Usage {
                prompt_tokens: 10,
                completion_tokens: 20,
                cost_usd: Some(0.001),
            }
        );
        assert_eq!(provider.complete(&request()).await, Err(AiError::Auth));
        assert!(matches!(
            provider.complete(&request()).await,
            Err(AiError::BadResponse(_))
        ));
        assert_eq!(provider.requests(), vec![request(); 3]);
    }

    #[tokio::test]
    async fn cost_can_be_unknown() {
        let provider = FakeProvider::responder(|_| Ok("a".into())).with_cost(None);
        let answer = provider.complete(&request()).await.unwrap();
        assert_eq!(answer.usage.cost_usd, None);
    }
}
