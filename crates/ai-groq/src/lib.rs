//! Groq, reached through the shared OpenAI-compatible client.

use aituner_ai::openai_compat::OpenAiCompatible;

const BASE_URL: &str = "https://api.groq.com/openai/v1";

/// A provider that asks `model` on Groq. Groq reports no price.
pub fn groq(api_key: impl Into<String>, model: impl Into<String>) -> OpenAiCompatible {
    OpenAiCompatible::new("groq", BASE_URL, api_key, model).without_cost()
}

#[cfg(test)]
mod tests {
    use aituner_ai::{ChatMessage, CompletionRequest, Provider, Purpose, Role};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn request() -> CompletionRequest {
        CompletionRequest {
            purpose: Purpose::Qualification,
            messages: vec![ChatMessage {
                role: Role::User,
                content: "Reply with the word ready.".into(),
            }],
        }
    }

    #[test]
    fn points_at_groq() {
        let provider = groq("test-key-not-real", "some-model");
        assert_eq!(provider.name(), "groq");
        assert_eq!(provider.base_url, "https://api.groq.com/openai/v1");
        assert_eq!(provider.model, "some-model");
    }

    #[tokio::test]
    async fn groq_cost_is_none() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "ready"}}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "cost": 0.5}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let provider = groq("test-key-not-real", "some-model").with_base_url(server.uri());
        let answer = provider.complete(&request()).await.unwrap();
        assert_eq!(answer.usage.prompt_tokens, 3);
        assert_eq!(answer.usage.completion_tokens, 1);
        assert_eq!(answer.usage.cost_usd, None);
    }

    #[tokio::test]
    #[ignore = "calls the real provider; needs GROQ_API_KEY and GROQ_MODEL"]
    async fn real_groq_smoke() {
        let key = std::env::var("GROQ_API_KEY").expect("GROQ_API_KEY is set");
        let model = std::env::var("GROQ_MODEL").expect("GROQ_MODEL is set");
        let answer = groq(key, model).complete(&request()).await.unwrap();
        assert!(!answer.text.is_empty());
        assert!(answer.usage.prompt_tokens > 0);
    }
}
