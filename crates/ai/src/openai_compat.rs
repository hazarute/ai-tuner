//! Client for providers that speak the OpenAI chat-completions protocol.

use std::fmt;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

use crate::extract::MAX_ANSWER_BYTES;
use crate::provider::{AiError, BoxFuture, Completion, CompletionRequest, Provider, Usage};

/// Longest a whole HTTP exchange may take.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest the connection may take to open.
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Most of a response body that is read, in bytes: room for an answer at its
/// largest plus the envelope around it. A longer body is a bad response.
pub const MAX_BODY_BYTES: usize = 4 * MAX_ANSWER_BYTES;

const RETRY_DELAY: Duration = Duration::from_secs(2);
const TEMPERATURE: f64 = 0.2;
/// Longest part of an error body kept in [`AiError::Http`], in characters.
const ERROR_BODY_CHARS: usize = 500;
/// What stands in place of the API key.
const HIDDEN: &str = "***";

/// One model behind an OpenAI-compatible endpoint.
#[derive(Clone)]
pub struct OpenAiCompatible {
    /// Endpoint root; `/chat/completions` is appended to it.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub name: &'static str,
    pub extra_headers: Vec<(String, String)>,
    /// Pause before the single retry of a rate-limited or failed request.
    pub retry_delay: Duration,
    /// Longest a whole HTTP exchange may take.
    pub timeout: Duration,
    reports_cost: bool,
}

impl OpenAiCompatible {
    pub fn new(
        name: &'static str,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            name,
            extra_headers: Vec::new(),
            retry_delay: RETRY_DELAY,
            timeout: HTTP_TIMEOUT,
            reports_cost: true,
        }
    }

    /// Sends requests to another endpoint root.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// For providers whose answers carry no trustworthy price.
    pub fn without_cost(mut self) -> Self {
        self.reports_cost = false;
        self
    }

    fn authorization(&self) -> Result<HeaderValue, AiError> {
        // A key that cannot be put in a header can never be accepted.
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.api_key))
            .map_err(|_| AiError::Auth)?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// Removes the API key from text that came from outside.
    fn redact(&self, text: &str) -> String {
        if self.api_key.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.api_key, HIDDEN)
        }
    }

    /// Classifies a transport error. Only a connection that never opened
    /// means the provider saw nothing; a timeout or a cut body may have been
    /// charged.
    fn transport_error(&self, error: reqwest::Error) -> AiError {
        // `reqwest` keeps the actual cause in the source chain.
        let mut why = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            why = format!("{why}: {cause}");
            source = cause.source();
        }
        let why = self.redact(&why);
        if error.is_connect() {
            AiError::Unreachable(why)
        } else {
            AiError::Timeout(why)
        }
    }

    /// Makes one HTTP exchange and returns the status with the whole body.
    async fn post(&self, client: &Client, body: &Value) -> Result<(StatusCode, String), AiError> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut request = client
            .post(url)
            .header(AUTHORIZATION, self.authorization()?)
            .json(body);
        for (name, value) in &self.extra_headers {
            request = request.header(name, value);
        }
        let mut response = request.send().await.map_err(|e| self.transport_error(e))?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| self.transport_error(e))?
        {
            if body.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(AiError::BadResponse(format!(
                    "the body is longer than {MAX_BODY_BYTES} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    }

    async fn send(&self, req: &CompletionRequest) -> Result<Completion, AiError> {
        // Built per call so that a TLS setup failure is an error, not a panic;
        // calls are far too rare for connection reuse to matter.
        let client = Client::builder()
            .timeout(self.timeout)
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .build()
            .map_err(|e| AiError::Unreachable(self.redact(&e.to_string())))?;
        let body = json!({
            "model": self.model,
            "messages": req.messages,
            "temperature": TEMPERATURE,
        });
        let (mut status, mut text) = self.post(&client, &body).await?;
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            tokio::time::sleep(self.retry_delay).await;
            (status, text) = self.post(&client, &body).await?;
        }
        match status {
            s if s.is_success() => self.read_completion(&text),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(AiError::Auth),
            StatusCode::TOO_MANY_REQUESTS => Err(AiError::RateLimited),
            _ => Err(AiError::Http {
                status: status.as_u16(),
                // Redact first: a cut could leave part of the key behind.
                body: self.redact(&text).chars().take(ERROR_BODY_CHARS).collect(),
            }),
        }
    }

    /// Takes what it needs from a successful body and ignores the rest.
    fn read_completion(&self, body: &str) -> Result<Completion, AiError> {
        let body: Value = serde_json::from_str(body)
            .map_err(|_| AiError::BadResponse("the body is not JSON".into()))?;
        // Read first: an answer without content may still have been charged.
        let usage = &body["usage"];
        let tokens = |field: &str| {
            usage[field]
                .as_u64()
                .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
        };
        let usage = Usage {
            prompt_tokens: tokens("prompt_tokens"),
            completion_tokens: tokens("completion_tokens"),
            cost_usd: usage["cost"].as_f64().filter(|_| self.reports_cost),
        };
        let model = self.redact(body["model"].as_str().unwrap_or(&self.model));
        match body["choices"][0]["message"]["content"]
            .as_str()
            .filter(|content| !content.is_empty())
        {
            Some(content) => Ok(Completion {
                text: self.redact(content),
                usage,
                model,
            }),
            None => Err(AiError::EmptyAnswer { usage, model }),
        }
    }
}

impl fmt::Debug for OpenAiCompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatible")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("api_key", &HIDDEN)
            .field("model", &self.model)
            .field("extra_headers", &self.extra_headers)
            .field("retry_delay", &self.retry_delay)
            .field("timeout", &self.timeout)
            .field("reports_cost", &self.reports_cost)
            .finish()
    }
}

impl Provider for OpenAiCompatible {
    fn name(&self) -> &str {
        self.name
    }

    fn complete<'a>(
        &'a self,
        req: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, AiError>> {
        Box::pin(self.send(req))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tokio::net::TcpSocket;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::provider::{ChatMessage, Purpose, Role, Usage};

    const KEY: &str = "test-key-not-real";

    fn client(base_url: String) -> OpenAiCompatible {
        let mut client = OpenAiCompatible::new("test", base_url, KEY, "some-model");
        client.retry_delay = Duration::ZERO;
        client
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            purpose: Purpose::Plan,
            messages: vec![
                ChatMessage {
                    role: Role::System,
                    content: "rules".into(),
                },
                ChatMessage {
                    role: Role::User,
                    content: "question".into(),
                },
            ],
        }
    }

    fn answer(body: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    fn ready() -> ResponseTemplate {
        answer(json!({"choices": [{"message": {"content": "ready"}}]}))
    }

    /// A server that gives `response` to exactly `calls` requests.
    async fn server(response: ResponseTemplate, calls: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(response)
            .expect(calls)
            .mount(&server)
            .await;
        server
    }

    async fn ask(response: ResponseTemplate, calls: u64) -> Result<Completion, AiError> {
        let server = server(response, calls).await;
        client(server.uri()).complete(&request()).await
    }

    #[tokio::test]
    async fn sends_bearer_and_model() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("Authorization", "Bearer test-key-not-real"))
            .and(body_json(json!({
                "model": "some-model",
                "messages": [
                    {"role": "system", "content": "rules"},
                    {"role": "user", "content": "question"}
                ],
                "temperature": 0.2
            })))
            .respond_with(ready())
            .expect(1)
            .mount(&server)
            .await;

        let answer = client(server.uri()).complete(&request()).await.unwrap();
        assert_eq!(answer.text, "ready");
    }

    #[tokio::test]
    async fn trailing_slash_in_base_url_is_ignored() {
        let server = server(ready(), 1).await;
        let client = client(format!("{}/", server.uri()));
        assert!(client.complete(&request()).await.is_ok());
    }

    #[test]
    fn authorization_header_is_sensitive() {
        let value = client(String::new()).authorization().unwrap();
        assert!(value.is_sensitive());
    }

    #[test]
    fn unsendable_key_is_an_auth_error() {
        let mut client = client(String::new());
        client.api_key = "test-key\nnot-real".into();
        assert_eq!(client.authorization(), Err(AiError::Auth));
    }

    #[tokio::test]
    async fn reads_content_and_usage_cost() {
        let completion = ask(
            answer(json!({
                "model": "served-model",
                "choices": [{"message": {"content": "ready"}}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 34, "cost": 0.0012}
            })),
            1,
        )
        .await
        .unwrap();
        assert_eq!(
            completion,
            Completion {
                text: "ready".into(),
                usage: Usage {
                    prompt_tokens: 12,
                    completion_tokens: 34,
                    cost_usd: Some(0.0012),
                },
                model: "served-model".into(),
            }
        );
    }

    #[tokio::test]
    async fn missing_usage_is_zero_tokens_and_no_cost() {
        let none = Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            cost_usd: None,
        };
        for usage in [json!(null), json!({}), json!({"prompt_tokens": null})] {
            let completion = ask(
                answer(json!({"choices": [{"message": {"content": "ready"}}], "usage": usage})),
                1,
            )
            .await
            .unwrap();
            assert_eq!(completion.usage, none);
        }
        let completion = ask(ready(), 1).await.unwrap();
        assert_eq!(completion.usage, none);
        assert_eq!(completion.model, "some-model");
    }

    #[tokio::test]
    async fn unexpected_body_is_a_bad_response() {
        let bodies = [
            "<html>gateway</html>",
            "[]",
            r#"{"choices": []}"#,
            r#"{"choices": [{"message": {}}]}"#,
            r#"{"choices": [{"message": {"content": null}}]}"#,
            r#"{"choices": [{"message": {"content": ""}}]}"#,
        ];
        for body in bodies {
            let result = ask(ResponseTemplate::new(200).set_body_string(body), 1).await;
            assert!(
                matches!(
                    result,
                    Err(AiError::BadResponse(_) | AiError::EmptyAnswer { .. })
                ),
                "{body}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn auth_error_maps() {
        for status in [401, 403] {
            let result = ask(ResponseTemplate::new(status), 1).await;
            assert_eq!(result, Err(AiError::Auth), "{status}");
        }
    }

    #[tokio::test]
    async fn payment_required_maps_to_http_402() {
        let response = ResponseTemplate::new(402).set_body_string("no credits");
        assert_eq!(
            ask(response, 1).await,
            Err(AiError::Http {
                status: 402,
                body: "no credits".into(),
            })
        );
    }

    #[tokio::test]
    async fn rate_limit_retried_once_then_error() {
        let result = ask(ResponseTemplate::new(429), 2).await;
        assert_eq!(result, Err(AiError::RateLimited));
    }

    #[tokio::test]
    async fn server_error_retried_once_then_error() {
        let result = ask(ResponseTemplate::new(503).set_body_string("down"), 2).await;
        assert_eq!(
            result,
            Err(AiError::Http {
                status: 503,
                body: "down".into(),
            })
        );
    }

    #[tokio::test]
    async fn server_error_then_success() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ready())
            .expect(1)
            .mount(&server)
            .await;

        let answer = client(server.uri()).complete(&request()).await.unwrap();
        assert_eq!(answer.text, "ready");
    }

    #[tokio::test]
    async fn error_body_is_cut_to_500_characters() {
        let response = ResponseTemplate::new(400).set_body_string("ş".repeat(600));
        assert_eq!(
            ask(response, 1).await,
            Err(AiError::Http {
                status: 400,
                body: "ş".repeat(500),
            })
        );
    }

    #[tokio::test]
    async fn echoed_key_is_replaced_before_the_cut() {
        // The key straddles the limit: cutting first would keep half of it.
        let filler = "x".repeat(495);
        let response = ResponseTemplate::new(400).set_body_string(format!("{filler}{KEY} tail"));
        assert_eq!(
            ask(response, 1).await,
            Err(AiError::Http {
                status: 400,
                body: format!("{filler}*** t"),
            })
        );
    }

    #[tokio::test]
    async fn echoed_key_is_replaced_in_an_answer() {
        let completion = ask(
            answer(json!({
                "model": format!("model {KEY}"),
                "choices": [{"message": {"content": format!("your key is {KEY}")}}]
            })),
            1,
        )
        .await
        .unwrap();
        assert_eq!(completion.text, "your key is ***");
        assert_eq!(completion.model, "model ***");
    }

    #[tokio::test]
    async fn connection_refused_is_unreachable() {
        // Bound but never listening: connections are refused, and no other
        // test's server can take the port while the socket lives.
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let result = client(format!("http://{address}"))
            .complete(&request())
            .await;
        match result {
            Err(AiError::Unreachable(why)) => assert!(!why.contains(KEY), "{why}"),
            other => panic!("expected Unreachable, got {other:?}"),
        }
        drop(socket);
    }

    #[tokio::test]
    async fn slow_answer_is_a_timeout_not_unreachable() {
        let server = server(ready().set_delay(Duration::from_millis(1500)), 1).await;
        let mut client = client(server.uri());
        client.timeout = Duration::from_millis(100);
        match client.complete(&request()).await {
            Err(AiError::Timeout(why)) => assert!(!why.contains(KEY), "{why}"),
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn body_cut_short_is_a_timeout_not_unreachable() {
        // Promises 1000 bytes, sends three and hangs up.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\nabc")
                .await
                .unwrap();
        });
        let result = client(format!("http://{address}"))
            .complete(&request())
            .await;
        assert!(matches!(result, Err(AiError::Timeout(_))), "{result:?}");
    }

    #[tokio::test]
    async fn oversized_body_is_a_bad_response() {
        // Valid JSON that would be read without the cap.
        let mut body = br#"{"choices": [{"message": {"content": "ready"}}]}"#.to_vec();
        body.resize(MAX_BODY_BYTES + 1, b' ');
        let result = ask(ResponseTemplate::new(200).set_body_bytes(body), 1).await;
        assert!(matches!(result, Err(AiError::BadResponse(_))), "{result:?}");
    }

    #[tokio::test]
    async fn body_at_the_cap_is_still_read() {
        let mut body = br#"{"choices": [{"message": {"content": "ready"}}]}"#.to_vec();
        body.resize(MAX_BODY_BYTES, b' ');
        let completion = ask(ResponseTemplate::new(200).set_body_bytes(body), 1).await;
        assert_eq!(completion.unwrap().text, "ready");
    }

    #[tokio::test]
    async fn empty_answer_keeps_the_reported_usage() {
        let result = ask(
            answer(json!({
                "model": "served-model",
                "choices": [{"message": {"content": ""}}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 34, "cost": 0.0012}
            })),
            1,
        )
        .await;
        assert_eq!(
            result,
            Err(AiError::EmptyAnswer {
                usage: Usage {
                    prompt_tokens: 12,
                    completion_tokens: 34,
                    cost_usd: Some(0.0012),
                },
                model: "served-model".into(),
            })
        );
    }

    #[test]
    fn debug_hides_key() {
        let shown = format!("{:?}", client("http://127.0.0.1".into()));
        assert!(shown.contains("***"), "{shown}");
        assert!(shown.contains("some-model"), "{shown}");
        assert!(!shown.contains(KEY), "{shown}");
    }
}
