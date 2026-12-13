//! The Claude client: a small trait so tests use a fake, and the HTTP implementation that calls
//! the Messages API (`POST /v1/messages`).
//!
//! Rust has no official Anthropic SDK, so [`HttpClaude`] sends the documented raw HTTP request.
//! It never retries a request it could not send: that is reported as [`Error::Offline`] at once.

use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use wikihelp_core::{Error, Result};

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
}

/// What the answerer asks Claude: model-independent, so a fake can inspect it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeRequest {
    pub system: String,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: u32,
    /// JSON schema the reply must follow (structured outputs), if any.
    pub schema: Option<Value>,
}

/// Claude's reply: the text blocks joined, and why it stopped.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeResponse {
    pub text: String,
    /// `end_turn`, `max_tokens`, `refusal`, ...
    pub stop_reason: Option<String>,
}

/// Sends one request to Claude. [`HttpClaude`] is the real one; `crate::fake::FakeClaude`
/// replays scripted replies in tests.
#[async_trait]
pub trait ClaudeClient: Send + Sync {
    /// Fails with `Error::MissingKey("Claude")` when no key is set, `Error::Offline` when the
    /// request cannot be sent, and `Error::Api` when the API answers with an error status.
    async fn send(&self, request: &ClaudeRequest) -> Result<ClaudeResponse>;
}

/// Settings for [`HttpClaude`].
#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    pub base_url: String,
    /// A Haiku-class model: fast and cheap enough for a 2–3 second answer.
    pub model: String,
    /// Value of the `anthropic-version` header.
    pub api_version: String,
    /// `output_config.effort`; `None` leaves the model default.
    pub effort: Option<String>,
    /// Sends `thinking: {"type": "disabled"}` (allowed on Haiku at effort `high` or below).
    /// Off by default: low effort already keeps thinking short; turn this on if latency
    /// measurements show thinking still costs too much.
    pub disable_thinking: bool,
    /// Whole-request timeout. A timeout is reported as offline.
    pub timeout: Duration,
    pub connect_timeout: Duration,
    /// Extra attempts after an overloaded / rate-limited / server-error status.
    pub max_retries: u32,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com".into(),
            model: "claude-haiku-5-5".into(),
            api_version: "2026-10-21".into(),
            effort: Some("low".into()),
            disable_thinking: false,
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(5),
            max_retries: 1,
        }
    }
}

/// Environment variable read by [`HttpClaude::from_env`] (development only; the app passes
/// the key from the OS credential store).
pub const API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// The Messages API over HTTPS.
pub struct HttpClaude {
    http: reqwest::Client,
    config: ClaudeConfig,
    key: RwLock<Option<String>>,
}

impl HttpClaude {
    /// A client with the given key. `None` (or an empty key) makes every request fail with
    /// `Error::MissingKey("Claude")` until [`HttpClaude::set_api_key`] is called.
    pub fn new(config: ClaudeConfig, api_key: Option<String>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .timeout(config.timeout)
            .connect_timeout(config.connect_timeout);
        if is_local(&config.base_url) {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| Error::Other(format!("cannot build HTTP client: {e}")))?;
        Ok(Self {
            http,
            config,
            key: RwLock::new(clean_key(api_key)),
        })
    }

    /// A client whose key comes from `ANTHROPIC_API_KEY`, if set.
    pub fn from_env(config: ClaudeConfig) -> Result<Self> {
        Self::new(config, std::env::var(API_KEY_ENV).ok())
    }

    /// Replaces the key (settings screen).
    pub fn set_api_key(&self, api_key: Option<String>) {
        if let Ok(mut key) = self.key.write() {
            *key = clean_key(api_key);
        }
    }

    pub fn config(&self) -> &ClaudeConfig {
        &self.config
    }

    /// Checks `key` (not the stored one) against `GET {base_url}/v1/models?limit=1`. Free: no
    /// tokens are billed. Does not change the stored key.
    ///
    /// The key is trimmed; an empty key fails with `Error::MissingKey("Claude")` without
    /// sending anything. An error status (401 for a rejected key) is `Error::Api`; a request
    /// that cannot be sent or times out is `Error::Offline`. Never retried.
    pub async fn check_key(&self, key: &str) -> Result<()> {
        let key = key.trim();
        if key.is_empty() {
            return Err(Error::MissingKey("Claude"));
        }
        let url = format!(
            "{}/v1/models?limit=1",
            self.config.base_url.trim_end_matches('/')
        );
        let response = self
            .http
            .get(&url)
            .header("x-api-key", key)
            .header("anthropic-version", &self.config.api_version)
            .send()
            .await
            .map_err(offline)?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.map_err(offline)?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(api_error(status, &bytes))
        }
    }

    /// The JSON body sent to `/v1/messages`.
    pub fn body(&self, request: &ClaudeRequest) -> Value {
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|m| json!({ "role": m.role.as_str(), "content": m.content }))
            .collect();
        let mut body = json!({
            "model": self.config.model,
            "max_tokens": request.max_tokens,
            "system": request.system,
            "messages": messages,
        });
        let mut output_config = serde_json::Map::new();
        if let Some(effort) = &self.config.effort {
            output_config.insert("effort".into(), json!(effort));
        }
        if let Some(schema) = &request.schema {
            output_config.insert(
                "format".into(),
                json!({ "type": "json_schema", "schema": schema }),
            );
        }
        if !output_config.is_empty() {
            body["output_config"] = Value::Object(output_config);
        }
        if self.config.disable_thinking {
            body["thinking"] = json!({ "type": "disabled" });
        }
        body
    }
}

fn clean_key(key: Option<String>) -> Option<String> {
    key.map(|k| k.trim().to_owned()).filter(|k| !k.is_empty())
}

fn is_local(url: &str) -> bool {
    let rest = url
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    rest.starts_with("127.0.0.1") || rest.starts_with("localhost") || rest.starts_with("[::1]")
}

/// Statuses worth one more try: timeout, conflict, rate limit, server errors, overloaded.
fn retryable(status: u16) -> bool {
    matches!(status, 408 | 409 | 429) || status >= 500
}

fn offline(e: reqwest::Error) -> Error {
    if e.is_builder() {
        Error::Other(format!("bad Claude request: {e}"))
    } else if e.is_timeout() {
        Error::Offline(format!("Claude did not answer in time: {e}"))
    } else {
        Error::Offline(e.to_string())
    }
}

#[async_trait]
impl ClaudeClient for HttpClaude {
    async fn send(&self, request: &ClaudeRequest) -> Result<ClaudeResponse> {
        let key = self
            .key
            .read()
            .ok()
            .and_then(|k| k.clone())
            .ok_or(Error::MissingKey("Claude"))?;
        let url = format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'));
        let body = serde_json::to_vec(&self.body(request))
            .map_err(|e| Error::Other(format!("cannot encode Claude request: {e}")))?;

        let mut attempt = 0;
        loop {
            let response = self
                .http
                .post(&url)
                .header("x-api-key", &key)
                .header("anthropic-version", &self.config.api_version)
                .header("content-type", "application/json")
                .body(body.clone())
                .send()
                .await
                .map_err(offline)?;
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<f64>().ok());
            let bytes = response.bytes().await.map_err(offline)?;

            if (200..300).contains(&status) {
                return parse_response(&bytes);
            }
            if attempt < self.config.max_retries && retryable(status) {
                attempt += 1;
                // Keep the wait short: the player is waiting for the answer.
                let wait = retry_after.unwrap_or(0.5).clamp(0.0, 2.0);
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                continue;
            }
            return Err(api_error(status, &bytes));
        }
    }
}

#[derive(Deserialize)]
struct ApiResponse {
    #[serde(default)]
    content: Vec<ApiBlock>,
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct ApiBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

fn parse_response(bytes: &[u8]) -> Result<ClaudeResponse> {
    let r: ApiResponse = serde_json::from_slice(bytes)
        .map_err(|e| Error::Other(format!("unreadable reply from Claude: {e}")))?;
    // Read blocks by type: a reply can start with thinking blocks.
    let text = r
        .content
        .iter()
        .filter(|b| b.kind == "text")
        .filter_map(|b| b.text.as_deref())
        .collect::<Vec<_>>()
        .join("");
    Ok(ClaudeResponse {
        text,
        stop_reason: r.stop_reason,
    })
}

/// `Error::Api` for an error status, with the message read from the error body.
fn api_error(status: u16, bytes: &[u8]) -> Error {
    Error::Api {
        service: "Claude",
        status,
        message: error_message(bytes),
    }
}

/// The `error.message` of an API error body, or the start of the raw body.
fn error_message(bytes: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Body {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        #[serde(rename = "type")]
        kind: Option<String>,
        message: Option<String>,
    }
    match serde_json::from_slice::<Body>(bytes) {
        Ok(Body { error }) => match (error.kind, error.message) {
            (Some(kind), Some(message)) => format!("{kind}: {message}"),
            (None, Some(message)) => message,
            (Some(kind), None) => kind,
            (None, None) => "unknown error".into(),
        },
        Err(_) => String::from_utf8_lossy(bytes).chars().take(200).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// A request the local test server received.
    struct Received {
        head: String,
        body: Value,
    }

    /// A one-thread HTTP server on 127.0.0.1 that answers each connection with the next
    /// canned (status, extra headers, body) and reports what it received. Nothing leaves the
    /// machine.
    fn serve(replies: Vec<(u16, &'static str, String)>) -> (String, mpsc::Receiver<Received>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for (status, headers, body) in replies {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                let mut buf = vec![0; len];
                reader.read_exact(&mut buf).unwrap();
                tx.send(Received {
                    head: head.to_lowercase(),
                    body: serde_json::from_slice(&buf).unwrap_or(Value::Null),
                })
                .unwrap();
                let mut stream = stream;
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            }
        });
        (url, rx)
    }

    fn request() -> ClaudeRequest {
        ClaudeRequest {
            system: "system prompt".into(),
            messages: vec![ChatMessage {
                role: Role::User,
                content: "question".into(),
            }],
            max_tokens: 1024,
            schema: Some(json!({"type": "object"})),
        }
    }

    fn client(url: &str, key: Option<&str>) -> HttpClaude {
        let config = ClaudeConfig {
            base_url: url.into(),
            timeout: Duration::from_secs(10),
            ..ClaudeConfig::default()
        };
        HttpClaude::new(config, key.map(str::to_owned)).unwrap()
    }

    const OK_BODY: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-haiku-5-5",
        "content":[{"type":"thinking","thinking":"","signature":"x"},{"type":"text","text":"{\"answer\":\"hi\"}"}],
        "stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}}"#;

    #[tokio::test]
    async fn sends_the_documented_request_and_reads_text_blocks() {
        let (url, rx) = serve(vec![(200, "", OK_BODY.into())]);
        let reply = client(&url, Some("test-key"))
            .send(&request())
            .await
            .unwrap();
        assert_eq!(reply.text, r#"{"answer":"hi"}"#);
        assert_eq!(reply.stop_reason.as_deref(), Some("end_turn"));

        let got = rx.recv().unwrap();
        assert!(got.head.starts_with("post /v1/messages "), "{}", got.head);
        assert!(got.head.contains("x-api-key: test-key"));
        assert!(got.head.contains("anthropic-version: 2026-10-21"));
        assert_eq!(got.body["model"], "claude-haiku-5-5");
        assert_eq!(got.body["max_tokens"], 1024);
        assert_eq!(got.body["system"], "system prompt");
        assert_eq!(got.body["messages"][0]["role"], "user");
        assert_eq!(got.body["messages"][0]["content"], "question");
        assert_eq!(got.body["output_config"]["effort"], "low");
        assert_eq!(got.body["output_config"]["format"]["type"], "json_schema");
        assert!(got.body.get("temperature").is_none());
        assert!(got.body.get("thinking").is_none());
    }

    #[tokio::test]
    async fn error_status_becomes_api_error() {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#;
        let (url, _rx) = serve(vec![(400, "", body.into())]);
        let err = client(&url, Some("k")).send(&request()).await.unwrap_err();
        match err {
            Error::Api {
                service,
                status,
                message,
            } => {
                assert_eq!((service, status), ("Claude", 400));
                assert_eq!(message, "invalid_request_error: bad");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn retries_once_when_overloaded() {
        let overloaded = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
        let (url, rx) = serve(vec![
            (529, "retry-after: 0\r\n", overloaded.into()),
            (200, "", OK_BODY.into()),
        ]);
        let reply = client(&url, Some("k")).send(&request()).await.unwrap();
        assert_eq!(reply.text, r#"{"answer":"hi"}"#);
        assert_eq!(rx.try_iter().count(), 2);
    }

    #[tokio::test]
    async fn unreachable_server_is_offline() {
        // Bind a port, then close it so nothing listens there.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = client(&format!("http://127.0.0.1:{port}"), Some("k"))
            .send(&request())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
    }

    #[tokio::test]
    async fn missing_key_is_reported_before_sending() {
        let c = client("http://127.0.0.1:9", None);
        let err = c.send(&request()).await.unwrap_err();
        assert!(matches!(err, Error::MissingKey("Claude")), "{err:?}");

        c.set_api_key(Some("   ".into()));
        let err = c.send(&request()).await.unwrap_err();
        assert!(matches!(err, Error::MissingKey("Claude")));
    }

    #[test]
    fn disabled_thinking_is_sent_when_configured() {
        let config = ClaudeConfig {
            disable_thinking: true,
            effort: None,
            ..ClaudeConfig::default()
        };
        let body = HttpClaude::new(config, None).unwrap().body(&request());
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body["output_config"].get("effort").is_none());
    }

    const MODELS_BODY: &str = r#"{"data":[{"type":"model","id":"claude-haiku-5-5",
        "display_name":"Claude Haiku 5.5","created_at":"2026-10-01T00:00:00Z"}],
        "has_more":true,"first_id":"claude-haiku-5-5","last_id":"claude-haiku-5-5"}"#;

    #[tokio::test]
    async fn check_key_lists_one_model_with_the_given_key() {
        let (url, rx) = serve(vec![(200, "", MODELS_BODY.into())]);
        // The stored key must not be used, and the given one is trimmed.
        let c = client(&url, Some("stored-key"));
        c.check_key("  new-key\n").await.unwrap();

        let got = rx.recv().unwrap();
        assert!(
            got.head.starts_with("get /v1/models?limit=1 "),
            "{}",
            got.head
        );
        assert!(got.head.contains("x-api-key: new-key\r\n"), "{}", got.head);
        assert!(!got.head.contains("stored-key"), "{}", got.head);
        assert!(got.head.contains("anthropic-version: 2026-10-21"));
        assert_eq!(got.body, Value::Null, "a GET has no body");
    }

    #[tokio::test]
    async fn check_key_rejected_key_is_api_error() {
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"},"request_id":"req_1"}"#;
        let (url, _rx) = serve(vec![(401, "", body.into())]);
        // Works without a stored key.
        let err = client(&url, None).check_key("sk-bad").await.unwrap_err();
        match err {
            Error::Api {
                service,
                status,
                message,
            } => {
                assert_eq!((service, status), ("Claude", 401));
                assert_eq!(message, "authentication_error: invalid x-api-key");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn check_key_does_not_retry() {
        let overloaded = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
        let (url, rx) = serve(vec![
            (529, "retry-after: 0\r\n", overloaded.into()),
            (200, "", MODELS_BODY.into()),
        ]);
        let err = client(&url, None).check_key("k").await.unwrap_err();
        assert!(matches!(err, Error::Api { status: 529, .. }), "{err:?}");
        assert_eq!(rx.try_iter().count(), 1);
    }

    #[tokio::test]
    async fn check_key_unreachable_server_is_offline() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = client(&format!("http://127.0.0.1:{port}"), None)
            .check_key("k")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
    }

    #[tokio::test]
    async fn check_key_empty_key_is_missing_and_nothing_is_sent() {
        let (url, rx) = serve(vec![(200, "", MODELS_BODY.into())]);
        // A stored key is no fallback: the given key is what gets checked.
        let c = client(&url, Some("stored-key"));
        for key in ["", "  \t\r\n"] {
            let err = c.check_key(key).await.unwrap_err();
            assert!(matches!(err, Error::MissingKey("Claude")), "{err:?}");
        }
        // The server reports a request before answering it, so one would already be here.
        assert!(rx.try_recv().is_err(), "a request was sent");
    }
}
