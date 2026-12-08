//! OpenRouter, reached through the shared OpenAI-compatible client.

use aituner_ai::openai_compat::OpenAiCompatible;

const BASE_URL: &str = "https://openrouter.ai/api/v1";

/// A provider that asks `model` on OpenRouter.
pub fn openrouter(api_key: impl Into<String>, model: impl Into<String>) -> OpenAiCompatible {
    let mut provider = OpenAiCompatible::new("openrouter", BASE_URL, api_key, model);
    provider.extra_headers = vec![
        ("X-Title".into(), "AI Tuner".into()),
        (
            "HTTP-Referer".into(),
            "https://github.com/hazarute/ai-tuner".into(),
        ),
    ];
    provider
}

#[cfg(test)]
mod tests {
    use aituner_ai::{ChatMessage, CompletionRequest, Provider, Purpose, Role};
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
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
    fn points_at_openrouter() {
        let provider = openrouter("test-key-not-real", "some/model");
        assert_eq!(provider.name(), "openrouter");
        assert_eq!(provider.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(provider.model, "some/model");
    }

    #[tokio::test]
    async fn sends_app_headers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("X-Title", "AI Tuner"))
            .and(header(
                "HTTP-Referer",
                "https://github.com/hazarute/ai-tuner",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "ready"}}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "cost": 0.5}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let provider = openrouter("test-key-not-real", "some/model").with_base_url(server.uri());
        let answer = provider.complete(&request()).await.unwrap();
        assert_eq!(answer.usage.cost_usd, Some(0.5));
    }

    #[tokio::test]
    #[ignore = "calls the real provider; needs OPENROUTER_API_KEY and OPENROUTER_MODEL"]
    async fn real_openrouter_smoke() {
        let key = std::env::var("OPENROUTER_API_KEY").expect("OPENROUTER_API_KEY is set");
        let model = std::env::var("OPENROUTER_MODEL").expect("OPENROUTER_MODEL is set");
        let answer = openrouter(key, model).complete(&request()).await.unwrap();
        assert!(!answer.text.is_empty());
        assert!(answer.usage.prompt_tokens > 0);
    }
}
