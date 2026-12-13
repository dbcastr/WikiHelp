//! A scripted Claude client for tests (this crate's and the app's). It never touches the
//! network: each `send` returns the next queued reply and records the request.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;
use wikihelp_core::{Error, Result};

use crate::claude::{ClaudeClient, ClaudeRequest, ClaudeResponse};

#[derive(Default)]
pub struct FakeClaude {
    replies: Mutex<VecDeque<Result<ClaudeResponse>>>,
    requests: Mutex<Vec<ClaudeRequest>>,
}

impl FakeClaude {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a reply with raw text and stop reason `end_turn`.
    pub fn push_text(&self, text: impl Into<String>) {
        self.push(Ok(ClaudeResponse {
            text: text.into(),
            stop_reason: Some("end_turn".into()),
        }));
    }

    /// Queues a structured reply in the shape `prompts/reply_schema.json` describes.
    pub fn push_reply(
        &self,
        answer: &str,
        found: bool,
        gate: Option<&str>,
        stage: Option<&str>,
        sources: &[usize],
    ) {
        self.push_text(reply_json(answer, found, gate, stage, sources));
    }

    /// Queues a safety refusal.
    pub fn push_refusal(&self) {
        self.push(Ok(ClaudeResponse {
            text: String::new(),
            stop_reason: Some("refusal".into()),
        }));
    }

    /// Queues an error, e.g. `Error::Offline`.
    pub fn push_error(&self, error: Error) {
        self.push(Err(error));
    }

    fn push(&self, reply: Result<ClaudeResponse>) {
        self.replies.lock().unwrap().push_back(reply);
    }

    /// Number of requests sent so far.
    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Every request sent so far, oldest first.
    pub fn requests(&self) -> Vec<ClaudeRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// The text of the last request's final user message.
    pub fn last_message(&self) -> Option<String> {
        self.requests
            .lock()
            .unwrap()
            .last()
            .and_then(|r| r.messages.last())
            .map(|m| m.content.clone())
    }
}

/// A reply in the shape `prompts/reply_schema.json` describes.
pub fn reply_json(
    answer: &str,
    found: bool,
    gate: Option<&str>,
    stage: Option<&str>,
    sources: &[usize],
) -> String {
    json!({
        "sources": sources,
        "found": found,
        "gate": gate,
        "answer": answer,
        "stage": stage,
    })
    .to_string()
}

#[async_trait]
impl ClaudeClient for FakeClaude {
    async fn send(&self, request: &ClaudeRequest) -> Result<ClaudeResponse> {
        self.requests.lock().unwrap().push(request.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(Error::Other("FakeClaude: no reply queued".into())))
    }
}
