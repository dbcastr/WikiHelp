//! OpenAI text to speech (PLAN step 15): a small trait so tests use a fake, and the HTTP
//! client for OpenAI's Speech API (`POST /v1/audio/speech`).
//!
//! The request asks for `pcm` (24 kHz, 16-bit signed little-endian, mono, no header), which
//! OpenAI recommends for the fastest response, and the body is read as it streams in, so
//! playback starts with the first chunk instead of after the whole file.
//!
//! Note: OpenAI shuts down every Speech API model (`tts-1`, `tts-1-hd`, `gpt-4o-mini-tts`) on
//! 2027-01-06. After that the API answers with an error, and the speaker falls back to Piper
//! (PLAN "Speech engine"; see [`crate::TtsSpeaker`]).

use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use wikihelp_core::{Error, Result, SpeechEngine};

/// Sample rate of OpenAI's `pcm` audio.
pub const OPENAI_PCM_RATE: u32 = 24_000;

/// Longest `input` one Speech API request takes, in characters.
pub const MAX_INPUT_CHARS: usize = 4096;

/// Longer answers are requested in parts of at most this many characters (about a minute of
/// speech), split at sentence ends. With 20 s of read-ahead, a 4096-character part would leave
/// its response unread for minutes and risk an idle timeout; at this size the next request
/// starts while the last part is still playing.
pub const OPENAI_PART_CHARS: usize = 1_000;
const _: () = assert!(OPENAI_PART_CHARS <= MAX_INPUT_CHARS);

/// The default model: OpenAI's recommended Speech API model, with every listed voice.
pub const DEFAULT_MODEL: &str = "gpt-4o-mini-tts";

/// The default voice (settled in PLAN.md). Every model, including the Realtime ones, has it.
pub const DEFAULT_VOICE: &str = "alloy";

/// Environment variable read by [`OpenAiTts::from_env`] (development only; the app passes the
/// key from the OS credential store).
pub const API_KEY_ENV: &str = "OPENAI_API_KEY";

/// Voices of `gpt-4o-mini-tts` (OpenAI docs, December 2026). OpenAI recommends `marin` and
/// `cedar` for the best quality.
const GPT_TTS_VOICES: &[&str] = &[
    "alloy", "ash", "ballad", "coral", "echo", "fable", "nova", "onyx", "sage", "shimmer", "verse",
    "marin", "cedar",
];

/// Voices of `tts-1` and `tts-1-hd`.
const TTS1_VOICES: &[&str] = &[
    "alloy", "ash", "coral", "echo", "fable", "onyx", "nova", "sage", "shimmer",
];

/// The voices `model` offers, for the settings screen.
pub fn voices_for(model: &str) -> &'static [&'static str] {
    if model.starts_with("tts-1") {
        TTS1_VOICES
    } else {
        GPT_TTS_VOICES
    }
}

/// The voices of [`DEFAULT_MODEL`], for the settings screen.
pub fn voices() -> &'static [&'static str] {
    voices_for(DEFAULT_MODEL)
}

/// Turns text into a stream of speech: OpenAI ([`OpenAiTts`]) or Piper
/// ([`crate::PiperSpeech`]) in the app, a fake in tests.
#[async_trait]
pub trait SpeechClient: Send + Sync {
    /// Which engine this is.
    fn engine(&self) -> SpeechEngine;

    /// `false` when this engine cannot speak at all right now (e.g. its voice is not
    /// downloaded), so it is not worth trying as a fallback.
    fn is_available(&self) -> bool {
        true
    }

    /// Sample rate of the audio [`Self::synthesize`] returns (mono, 16-bit).
    fn sample_rate(&self) -> u32;

    /// Longest text [`Self::synthesize`] takes, in characters.
    fn max_input_chars(&self) -> usize {
        MAX_INPUT_CHARS
    }

    /// Starts speaking `text` with `voice` and returns the audio as it arrives. Fails with
    /// `Error::MissingKey` before sending when no key is set, `Error::Offline` when the
    /// service can't be reached, and `Error::Api` when it answers with an error status.
    /// Dropping the future or the stream cancels the request.
    async fn synthesize(&self, text: &str, voice: &str) -> Result<Box<dyn PcmStream>>;
}

/// Speech audio arriving over the network.
#[async_trait]
pub trait PcmStream: Send {
    /// The next samples (never empty), or `None` at the end.
    async fn next_chunk(&mut self) -> Result<Option<Vec<i16>>>;
}

/// Settings for [`OpenAiTts`].
#[derive(Debug, Clone)]
pub struct TtsConfig {
    /// Scheme and host, without `/v1` (the client adds it), e.g. `https://api.openai.com`.
    pub base_url: String,
    /// `gpt-4o-mini-tts` (default), `tts-1` or `tts-1-hd`.
    pub model: String,
    /// How to speak, e.g. "Speak quickly and clearly." `None` leaves the model's default
    /// delivery. Ignored by `tts-1` / `tts-1-hd`, so it is not sent to them.
    pub instructions: Option<String>,
    /// 0.25–4.0; `None` leaves the default (1.0). Only `tts-1` / `tts-1-hd` take it, so it
    /// is not sent to other models (for those, ask for a pace in `instructions`).
    pub speed: Option<f32>,
    pub connect_timeout: Duration,
    /// Longest wait for the response or for the next piece of audio. A timeout is reported as
    /// offline. (No whole-request limit: a long answer streams for as long as it plays.)
    pub read_timeout: Duration,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com".into(),
            model: DEFAULT_MODEL.into(),
            instructions: None,
            speed: None,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(15),
        }
    }
}

impl TtsConfig {
    /// The voices the configured model offers.
    pub fn voices(&self) -> &'static [&'static str] {
        voices_for(&self.model)
    }
}

/// OpenAI's Speech API over HTTPS.
pub struct OpenAiTts {
    http: reqwest::Client,
    config: TtsConfig,
    key: RwLock<Option<String>>,
}

impl OpenAiTts {
    /// A client with the given key. `None` (or an empty key) makes every request fail with
    /// `Error::MissingKey("OpenAI")` until [`Self::set_api_key`] is called.
    pub fn new(config: TtsConfig, api_key: Option<String>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout);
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

    /// A client whose key comes from `OPENAI_API_KEY`, if set.
    pub fn from_env(config: TtsConfig) -> Result<Self> {
        Self::new(config, std::env::var(API_KEY_ENV).ok())
    }

    /// Replaces the key (settings screen).
    pub fn set_api_key(&self, api_key: Option<String>) {
        if let Ok(mut key) = self.key.write() {
            *key = clean_key(api_key);
        }
    }

    /// `true` if a key is set.
    pub fn has_key(&self) -> bool {
        self.key.read().is_ok_and(|k| k.is_some())
    }

    pub fn config(&self) -> &TtsConfig {
        &self.config
    }

    /// The JSON body sent to `/v1/audio/speech`.
    pub fn body(&self, text: &str, voice: &str) -> Value {
        let mut body = json!({
            "model": self.config.model,
            "input": text,
            "voice": voice,
            "response_format": "pcm",
        });
        if let Some(instructions) = &self.config.instructions
            && !self.config.model.starts_with("tts-1")
        {
            body["instructions"] = json!(instructions);
        }
        if let Some(speed) = self.config.speed
            && self.config.model.starts_with("tts-1")
        {
            body["speed"] = json!(speed.clamp(0.25, 4.0));
        }
        body
    }

    /// Checks `key` (not the stored one) against OpenAI's `GET /v1/models`. Free: no tokens are
    /// billed. Does not change the stored key.
    ///
    /// For the settings screen, before saving a pasted key: `Ok(())` means the key works,
    /// `Error::Api` (401 for a wrong key) that OpenAI rejected it, `Error::Offline` that it
    /// could not be checked. A blank key fails with `Error::MissingKey("OpenAI")` without
    /// sending anything. No retries.
    pub async fn check_key(&self, key: &str) -> Result<()> {
        let key = key.trim();
        if key.is_empty() {
            return Err(Error::MissingKey("OpenAI"));
        }
        let response = self
            .http
            .get(self.endpoint("models"))
            .bearer_auth(key)
            .send()
            .await
            .map_err(offline)?;
        success(response).await.map(drop)
    }

    /// The URL of `path` under the API's `/v1`.
    fn endpoint(&self, path: &str) -> String {
        format!("{}/v1/{path}", self.config.base_url.trim_end_matches('/'))
    }
}

/// The response if its status is 2xx, else `Error::Api` with OpenAI's error message.
async fn success(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(response);
    }
    let bytes = response.bytes().await.map_err(offline)?;
    Err(Error::Api {
        service: "OpenAI",
        status,
        message: error_message(&bytes),
    })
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

fn offline(e: reqwest::Error) -> Error {
    if e.is_builder() {
        Error::Other(format!("bad OpenAI request: {e}"))
    } else if e.is_timeout() {
        Error::Offline(format!("OpenAI did not answer in time: {e}"))
    } else {
        Error::Offline(e.to_string())
    }
}

#[async_trait]
impl SpeechClient for OpenAiTts {
    fn engine(&self) -> SpeechEngine {
        SpeechEngine::OpenAi
    }

    fn sample_rate(&self) -> u32 {
        OPENAI_PCM_RATE
    }

    fn max_input_chars(&self) -> usize {
        OPENAI_PART_CHARS
    }

    async fn synthesize(&self, text: &str, voice: &str) -> Result<Box<dyn PcmStream>> {
        let key = self
            .key
            .read()
            .ok()
            .and_then(|k| k.clone())
            .ok_or(Error::MissingKey("OpenAI"))?;
        let body = serde_json::to_vec(&self.body(text, voice))
            .map_err(|e| Error::Other(format!("cannot encode OpenAI request: {e}")))?;
        let response = self
            .http
            .post(self.endpoint("audio/speech"))
            .bearer_auth(&key)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(offline)?;
        let response = success(response).await?;
        Ok(Box::new(HttpPcm {
            response,
            carry: None,
        }))
    }
}

/// The streamed body of a successful `/v1/audio/speech` response.
struct HttpPcm {
    response: reqwest::Response,
    /// A byte left over when a network chunk ended halfway through a sample.
    carry: Option<u8>,
}

#[async_trait]
impl PcmStream for HttpPcm {
    async fn next_chunk(&mut self) -> Result<Option<Vec<i16>>> {
        loop {
            let Some(bytes) = self.response.chunk().await.map_err(offline)? else {
                return Ok(None);
            };
            let samples = decode_pcm16(&mut self.carry, &bytes);
            if !samples.is_empty() {
                return Ok(Some(samples));
            }
        }
    }
}

/// Decodes little-endian 16-bit samples, carrying an odd trailing byte to the next call.
pub(crate) fn decode_pcm16(carry: &mut Option<u8>, bytes: &[u8]) -> Vec<i16> {
    let mut out = Vec::with_capacity(bytes.len() / 2 + 1);
    let mut rest = bytes;
    if let Some(low) = carry.take() {
        match rest.split_first() {
            Some((&high, tail)) => {
                out.push(i16::from_le_bytes([low, high]));
                rest = tail;
            }
            None => {
                *carry = Some(low);
                return out;
            }
        }
    }
    let (pairs, remainder) = rest.as_chunks::<2>();
    out.extend(pairs.iter().map(|&p| i16::from_le_bytes(p)));
    if let [odd] = remainder {
        *carry = Some(*odd);
    }
    out
}

/// The `error.message` of an OpenAI error body, or the start of the raw body.
fn error_message(bytes: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Body {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        message: Option<String>,
        code: Option<String>,
        #[serde(rename = "type")]
        kind: Option<String>,
    }
    match serde_json::from_slice::<Body>(bytes) {
        Ok(Body { error }) => {
            let label = error.code.or(error.kind);
            match (label, error.message) {
                (Some(label), Some(message)) if !message.is_empty() => {
                    format!("{label}: {message}")
                }
                (None, Some(message)) => message,
                (Some(label), _) => label,
                (None, None) => "unknown error".into(),
            }
        }
        Err(_) => String::from_utf8_lossy(bytes).chars().take(200).collect(),
    }
}

/// Splits text into pieces of at most `max_chars` characters for separate requests, at the
/// last sentence end that fits, else the last space, else mid-word. Empty text gives nothing.
pub fn split_text(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let mut parts = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let Some((limit, next)) = rest.char_indices().nth(max_chars) else {
            parts.push(rest.to_owned());
            break;
        };
        // Search one character past the limit, so a sentence that fits exactly still ends at
        // the space after it.
        let cut = break_point(&rest[..limit + next.len_utf8()]).unwrap_or(limit);
        let part = rest[..cut].trim();
        if !part.is_empty() {
            parts.push(part.to_owned());
        }
        rest = rest[cut..].trim_start();
    }
    parts
}

/// Byte index to cut `window` at: its last line break or whitespace after a sentence end, else
/// its last whitespace. `None` when there is neither (past the first character).
fn break_point(window: &str) -> Option<usize> {
    let bytes = window.as_bytes();
    (1..bytes.len())
        .rev()
        .find(|&i| {
            bytes[i] == b'\n'
                || (bytes[i].is_ascii_whitespace() && matches!(bytes[i - 1], b'.' | b'!' | b'?'))
        })
        .or_else(|| window.rfind(char::is_whitespace))
        .filter(|&i| i > 0)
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

    /// How the local test server answers one connection.
    struct Reply {
        status: u16,
        content_type: &'static str,
        /// Sent as separate HTTP chunks (chunked transfer encoding), `gap` apart.
        chunks: Vec<Vec<u8>>,
        gap: Duration,
    }

    impl Reply {
        fn pcm(chunks: Vec<Vec<u8>>) -> Self {
            Self {
                status: 200,
                content_type: "application/octet-stream",
                chunks,
                gap: Duration::from_millis(5),
            }
        }

        fn json(status: u16, body: &str) -> Self {
            Self {
                status,
                content_type: "application/json",
                chunks: vec![body.as_bytes().to_vec()],
                gap: Duration::ZERO,
            }
        }
    }

    /// A one-thread HTTP server on 127.0.0.1 that answers each connection with the next reply,
    /// streamed in chunks, and reports what it received. Nothing leaves the machine.
    fn serve(replies: Vec<Reply>) -> (String, mpsc::Receiver<Received>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for reply in replies {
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
                    "HTTP/1.1 {} X\r\ncontent-type: {}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
                    reply.status, reply.content_type
                )
                .unwrap();
                for chunk in &reply.chunks {
                    // The client may hang up early (a cancelled request); that ends the reply.
                    let sent = write!(stream, "{:x}\r\n", chunk.len())
                        .and_then(|()| stream.write_all(chunk))
                        .and_then(|()| stream.write_all(b"\r\n"))
                        .and_then(|()| stream.flush());
                    if sent.is_err() {
                        break;
                    }
                    std::thread::sleep(reply.gap);
                }
                let _ = stream.write_all(b"0\r\n\r\n");
            }
        });
        (url, rx)
    }

    fn client(url: &str, key: Option<&str>) -> OpenAiTts {
        let config = TtsConfig {
            base_url: url.into(),
            read_timeout: Duration::from_secs(5),
            ..TtsConfig::default()
        };
        OpenAiTts::new(config, key.map(str::to_owned)).unwrap()
    }

    fn le_bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    async fn read_all(mut stream: Box<dyn PcmStream>) -> Result<Vec<i16>> {
        let mut all = Vec::new();
        while let Some(chunk) = stream.next_chunk().await? {
            assert!(!chunk.is_empty());
            all.extend(chunk);
        }
        Ok(all)
    }

    #[tokio::test]
    async fn sends_the_documented_request_and_streams_pcm() {
        let samples: Vec<i16> = (0..1_000).map(|i| (i * 37 - 18_000) as i16).collect();
        let bytes = le_bytes(&samples);
        // Odd chunk sizes split samples across network chunks.
        let chunks = vec![
            bytes[..1].to_vec(),
            bytes[1..701].to_vec(),
            bytes[701..1_500].to_vec(),
            bytes[1_500..].to_vec(),
        ];
        let (url, rx) = serve(vec![Reply::pcm(chunks)]);
        let tts = client(&url, Some("test-key"));
        let stream = tts.synthesize("Hello there.", "coral").await.unwrap();
        assert_eq!(read_all(stream).await.unwrap(), samples);
        assert_eq!(tts.sample_rate(), 24_000);

        let got = rx.recv().unwrap();
        assert!(
            got.head.starts_with("post /v1/audio/speech "),
            "{}",
            got.head
        );
        assert!(got.head.contains("authorization: bearer test-key"));
        assert!(got.head.contains("content-type: application/json"));
        assert_eq!(got.body["model"], "gpt-4o-mini-tts");
        assert_eq!(got.body["input"], "Hello there.");
        assert_eq!(got.body["voice"], "coral");
        assert_eq!(got.body["response_format"], "pcm");
        assert!(got.body.get("instructions").is_none());
        assert!(got.body.get("speed").is_none());
    }

    #[tokio::test]
    async fn audio_arrives_before_the_response_ends() {
        let first = le_bytes(&[1, 2, 3]);
        let mut reply = Reply::pcm(vec![first, le_bytes(&[4])]);
        reply.gap = Duration::from_millis(400);
        let (url, _rx) = serve(vec![reply]);
        let started = std::time::Instant::now();
        let mut stream = client(&url, Some("k"))
            .synthesize("x", "alloy")
            .await
            .unwrap();
        assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![1, 2, 3]));
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "first chunk took {:?}",
            started.elapsed()
        );
        assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![4]));
        assert_eq!(stream.next_chunk().await.unwrap(), None);
    }

    #[tokio::test]
    async fn error_status_becomes_api_error() {
        let (url, _rx) = serve(vec![Reply::json(401, OPENAI_401)]);
        let err = client(&url, Some("bad"))
            .synthesize("x", "alloy")
            .await
            .err()
            .unwrap();
        match err {
            Error::Api {
                service,
                status,
                message,
            } => {
                assert_eq!((service, status), ("OpenAI", 401));
                assert_eq!(message, "invalid_api_key: Incorrect API key provided.");
            }
            other => panic!("unexpected {other:?}"),
        }

        let body = r#"{"error":{"message":"Invalid value for 'voice'.","type":"invalid_request_error","code":null}}"#;
        let (url, _rx) = serve(vec![Reply::json(400, body)]);
        let err = client(&url, Some("k"))
            .synthesize("x", "nobody")
            .await
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("400: invalid_request_error: Invalid value for 'voice'."),
            "{err}"
        );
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
            .synthesize("x", "alloy")
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
    }

    #[tokio::test]
    async fn stalled_stream_times_out_as_offline() {
        let mut reply = Reply::pcm(vec![le_bytes(&[1, 2]), le_bytes(&[3])]);
        reply.gap = Duration::from_secs(3);
        let (url, _rx) = serve(vec![reply]);
        let config = TtsConfig {
            base_url: url,
            read_timeout: Duration::from_millis(300),
            ..TtsConfig::default()
        };
        let tts = OpenAiTts::new(config, Some("k".into())).unwrap();
        let mut stream = tts.synthesize("x", "alloy").await.unwrap();
        assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![1, 2]));
        let err = stream.next_chunk().await.unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
    }

    #[tokio::test]
    async fn missing_key_is_reported_before_sending() {
        let tts = client("http://127.0.0.1:9", None);
        assert!(!tts.has_key());
        let err = tts.synthesize("x", "alloy").await.err().unwrap();
        assert!(matches!(err, Error::MissingKey("OpenAI")), "{err:?}");

        tts.set_api_key(Some("   ".into()));
        let err = tts.synthesize("x", "alloy").await.err().unwrap();
        assert!(matches!(err, Error::MissingKey("OpenAI")));
        tts.set_api_key(Some("sk-1".into()));
        assert!(tts.has_key());
    }

    const OPENAI_401: &str = r#"{"error":{"message":"Incorrect API key provided.","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#;

    #[tokio::test]
    async fn check_key_lists_models_with_the_given_key() {
        let models = r#"{"object":"list","data":[{"id":"gpt-4o-mini-tts","object":"model","created":1,"owned_by":"system"}]}"#;
        let (url, rx) = serve(vec![Reply::json(200, models)]);
        // A trailing slash on the base URL changes nothing, as for speech.
        let tts = client(&format!("{url}/"), Some("stored-key"));
        tts.check_key("  sk-pasted \n").await.unwrap();

        let got = rx.recv().unwrap();
        assert!(got.head.starts_with("get /v1/models "), "{}", got.head);
        // The pasted key, trimmed, not the stored one.
        assert!(
            got.head.contains("authorization: bearer sk-pasted\r\n"),
            "{}",
            got.head
        );
        assert!(!got.head.contains("stored-key"));
        assert_eq!(got.body, Value::Null);
        // The stored key is unchanged.
        assert_eq!(tts.key.read().unwrap().as_deref(), Some("stored-key"));
    }

    #[tokio::test]
    async fn check_key_reports_a_rejected_key() {
        let (url, rx) = serve(vec![Reply::json(401, OPENAI_401)]);
        let tts = client(&url, None);
        let err = tts.check_key("sk-wrong").await.unwrap_err();
        match err {
            Error::Api {
                service,
                status,
                message,
            } => {
                assert_eq!((service, status), ("OpenAI", 401));
                assert_eq!(message, "invalid_api_key: Incorrect API key provided.");
            }
            other => panic!("unexpected {other:?}"),
        }
        let got = rx.recv().unwrap();
        assert!(got.head.starts_with("get /v1/models "), "{}", got.head);
        assert!(got.head.contains("authorization: bearer sk-wrong\r\n"));
        // A rejected key is not stored.
        assert!(!tts.has_key());
    }

    #[tokio::test]
    async fn check_key_unreachable_server_is_offline() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = client(&format!("http://127.0.0.1:{port}"), None)
            .check_key("sk-1")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
    }

    #[tokio::test]
    async fn check_key_without_an_answer_times_out_as_offline() {
        // Accepts the connection, then says nothing.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(3));
        });
        let config = TtsConfig {
            base_url: url,
            read_timeout: Duration::from_millis(300),
            ..TtsConfig::default()
        };
        let tts = OpenAiTts::new(config, None).unwrap();
        let started = std::time::Instant::now();
        let err = tts.check_key("sk-1").await.unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn check_key_blank_is_missing_without_sending() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let tts = client(&url, Some("stored-key"));
        for key in ["", "   ", "\n\t "] {
            let err = tts.check_key(key).await.unwrap_err();
            assert!(matches!(err, Error::MissingKey("OpenAI")), "{err:?}");
        }
        // Nobody connected.
        let accepted = listener.accept();
        assert!(
            matches!(&accepted, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "{accepted:?}"
        );
        assert!(tts.has_key());
    }

    #[test]
    fn optional_fields_are_sent_when_set() {
        let config = TtsConfig {
            instructions: Some("Speak quickly.".into()),
            speed: Some(9.0),
            ..TtsConfig::default()
        };
        let body = OpenAiTts::new(config.clone(), None)
            .unwrap()
            .body("hi", "alloy");
        assert_eq!(body["instructions"], "Speak quickly.");
        // gpt-4o-mini-tts does not take speed.
        assert!(body.get("speed").is_none());

        // tts-1 takes speed (clamped) but not instructions.
        let config = TtsConfig {
            model: "tts-1".into(),
            ..config
        };
        let body = OpenAiTts::new(config, None).unwrap().body("hi", "alloy");
        assert!(body.get("instructions").is_none());
        assert_eq!(body["speed"], 4.0);
    }

    #[test]
    fn replies_are_requested_in_parts_of_about_a_minute() {
        let tts = OpenAiTts::new(TtsConfig::default(), None).unwrap();
        assert_eq!(tts.max_input_chars(), OPENAI_PART_CHARS);
        let long: String = (0..300).map(|i| format!("Sentence {i:03}. ")).collect();
        let parts = split_text(&long, tts.max_input_chars());
        assert_eq!(parts.len(), 5);
        assert!(parts.iter().all(|p| p.ends_with('.')));
    }

    #[test]
    fn voice_lists() {
        assert_eq!(voices().len(), 13);
        assert!(voices().contains(&DEFAULT_VOICE));
        assert!(voices().contains(&"marin") && voices().contains(&"cedar"));
        assert_eq!(voices_for("tts-1").len(), 9);
        assert!(!voices_for("tts-1-hd").contains(&"marin"));
        assert!(voices_for("tts-1").contains(&DEFAULT_VOICE));
        assert_eq!(TtsConfig::default().voices(), voices());
    }

    #[test]
    fn pcm_decoding_carries_odd_bytes() {
        let mut carry = None;
        assert_eq!(decode_pcm16(&mut carry, &[0x01]), Vec::<i16>::new());
        assert_eq!(carry, Some(0x01));
        assert_eq!(decode_pcm16(&mut carry, &[]), Vec::<i16>::new());
        assert_eq!(
            decode_pcm16(&mut carry, &[0x80, 0xff, 0x7f, 0x00]),
            vec![-32_767, i16::MAX]
        );
        assert_eq!(carry, Some(0x00));
        assert_eq!(decode_pcm16(&mut carry, &[0x80]), vec![i16::MIN]);
        assert_eq!(carry, None);
    }

    #[test]
    fn long_text_is_split_at_sentences() {
        assert!(split_text("   ", 100).is_empty());
        assert_eq!(split_text(" Short answer. ", 100), vec!["Short answer."]);

        let text = "First sentence here. Second one is longer! Third? Last words";
        let parts = split_text(text, 25);
        assert_eq!(
            parts,
            vec![
                "First sentence here.",
                "Second one is longer!",
                "Third? Last words"
            ]
        );
        assert!(parts.iter().all(|p| p.chars().count() <= 25));
        // A sentence exactly at the limit stays whole.
        assert_eq!(
            split_text("Exactly ten. Then more.", 12),
            vec!["Exactly ten.", "Then more."]
        );

        // No sentence end that fits: cut at a space; no space at all: cut mid-word.
        assert_eq!(
            split_text("alpha beta gamma delta", 12),
            vec!["alpha beta", "gamma delta"]
        );
        assert_eq!(split_text("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);

        // Counts characters, not bytes, and never cuts inside one.
        let parts = split_text("ééééé ééééé", 7);
        assert_eq!(parts, vec!["ééééé", "ééééé"]);

        // A list answer splits between lines.
        let list = "Ingredients:\n- Terra Blade\n- Meowmere\n- Star Wrath";
        let parts = split_text(list, 30);
        assert_eq!(parts[0], "Ingredients:\n- Terra Blade");
        assert_eq!(parts.concat().len() + parts.len() - 1, list.len());

        // Every character of an 11,000-character answer is kept, in order.
        let long: String = (0..1_000).map(|i| format!("Line {i:04}. ")).collect();
        let parts = split_text(&long, MAX_INPUT_CHARS);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_INPUT_CHARS));
        assert_eq!(parts.join(" "), long.trim());
    }
}
