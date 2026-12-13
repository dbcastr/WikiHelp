//! Prompt building and reply parsing.
//!
//! The prompt text lives in `crates/answer/prompts/` so it can be reviewed and tweaked without
//! touching code (rebuild after editing; the files are compiled in):
//! - `system.md`: the system prompt: ground rules, answer length per question kind, the
//!   progression-gate and stage labels, and the reply fields.
//! - `user.md`: layout of each question message; `{{name}}` placeholders are filled here.
//! - `reply_schema.json`: JSON schema of the reply (structured outputs).
//! - `ask_stage.txt`: asked, without an API call, the first time "what next" comes with no
//!   saved stage.
//! - `dont_know.txt`: shown whenever Claude reports that the excerpts don't cover a question.
//! - `acknowledge.txt`: the reply to a plain "thanks" / "ok cool", given without an API call.

use serde::Deserialize;
use serde_json::Value;
use wikihelp_core::{Error, Excerpt, ExcerptKind, QuestionKind, Result, Stage};

use crate::claude::{ChatMessage, ClaudeRequest, ClaudeResponse, Role};
use crate::memory::Exchange;

pub const SYSTEM_PROMPT: &str = include_str!("../prompts/system.md");
pub const USER_TEMPLATE: &str = include_str!("../prompts/user.md");
pub const REPLY_SCHEMA: &str = include_str!("../prompts/reply_schema.json");
const ASK_STAGE: &str = include_str!("../prompts/ask_stage.txt");
const DONT_KNOW: &str = include_str!("../prompts/dont_know.txt");

/// The question asked when "what next" comes with no saved stage.
pub fn ask_stage_text() -> &'static str {
    ASK_STAGE.trim()
}

/// The answer shown when the wiki excerpts don't cover a question.
pub fn dont_know_text() -> &'static str {
    DONT_KNOW.trim()
}

const ACKNOWLEDGE: &str = include_str!("../prompts/acknowledge.txt");

/// The reply to a plain acknowledgement such as "thanks".
pub fn acknowledgement_text() -> &'static str {
    ACKNOWLEDGE.trim()
}

/// Name of a question kind as the prompt uses it.
pub fn kind_name(kind: QuestionKind) -> &'static str {
    match kind {
        QuestionKind::Recipe => "recipe",
        QuestionKind::Fact => "fact",
        QuestionKind::Guide => "guide",
        QuestionKind::WhatNext => "what_next",
        QuestionKind::Other => "other",
    }
}

/// Fills `{{name}}` placeholders in one pass, so values that contain braces are left alone.
fn render(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 1024);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let name = after[..end].trim();
                match values.iter().find(|(k, _)| *k == name) {
                    Some((_, v)) => out.push_str(v),
                    None => out.push_str(&rest[start..start + 2 + end + 2]),
                }
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn attr(s: &str) -> String {
    s.replace('"', "'").replace(['<', '>'], "")
}

fn render_excerpts(excerpts: &[Excerpt]) -> String {
    if excerpts.is_empty() {
        return "(none found)".into();
    }
    excerpts
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let section = match (e.kind, &e.heading) {
                (ExcerptKind::Recipe, _) => "Recipes".to_owned(),
                (_, Some(h)) => h.clone(),
                (_, None) => "Introduction".to_owned(),
            };
            format!(
                "<excerpt id=\"{}\" page=\"{}\" section=\"{}\">\n{}\n</excerpt>",
                i + 1,
                attr(&e.page),
                attr(&section),
                e.text.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_recent(recent: &[Exchange]) -> String {
    if recent.is_empty() {
        return "(none)".into();
    }
    recent
        .iter()
        .map(|e| format!("Player: {}\nYou: {}", e.question.trim(), e.answer.trim()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Builds the request for one question.
pub(crate) fn build_request(
    question: &str,
    kind: QuestionKind,
    excerpts: &[Excerpt],
    recent: &[Exchange],
    stage: Option<&Stage>,
    max_tokens: u32,
) -> Result<ClaudeRequest> {
    let schema: Value = serde_json::from_str(REPLY_SCHEMA)
        .map_err(|e| Error::Other(format!("prompts/reply_schema.json is not valid JSON: {e}")))?;
    let excerpts = render_excerpts(excerpts);
    let recent = render_recent(recent);
    let stage = stage.map_or("unknown", |s| s.label.as_str());
    let content = render(
        USER_TEMPLATE,
        &[
            ("recent", &recent),
            ("stage", stage),
            ("kind", kind_name(kind)),
            ("excerpts", &excerpts),
            ("question", question.trim()),
        ],
    );
    Ok(ClaudeRequest {
        system: SYSTEM_PROMPT.trim().to_owned(),
        messages: vec![ChatMessage {
            role: Role::User,
            content: content.trim().to_owned(),
        }],
        max_tokens,
        schema: Some(schema),
    })
}

/// Claude's structured reply.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub(crate) struct Reply {
    #[serde(default)]
    pub sources: Vec<i64>,
    #[serde(default)]
    pub found: bool,
    #[serde(default)]
    pub gate: Option<String>,
    #[serde(default)]
    pub answer: String,
    #[serde(default)]
    pub stage: Option<String>,
}

/// Parses Claude's reply. A refusal counts as "not found"; a cut-off or unreadable reply is an
/// error.
pub(crate) fn parse_reply(response: &ClaudeResponse) -> Result<Reply> {
    match response.stop_reason.as_deref() {
        Some("refusal") => return Ok(Reply::default()),
        Some("max_tokens") => {
            return Err(Error::Other("Claude's reply was cut off".into()));
        }
        _ => {}
    }
    let text = response.text.trim();
    // Tolerate a fenced reply, in case structured outputs are switched off.
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .map(|t| t.trim_end().trim_end_matches("```"))
        .unwrap_or(text)
        .trim();
    serde_json::from_str(text)
        .map_err(|e| Error::Other(format!("unreadable reply from Claude: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_files_are_complete() {
        assert!(!SYSTEM_PROMPT.trim().is_empty());
        for name in ["recent", "stage", "kind", "excerpts", "question"] {
            assert!(USER_TEMPLATE.contains(&format!("{{{{{name}}}}}")), "{name}");
        }
        let schema: Value = serde_json::from_str(REPLY_SCHEMA).unwrap();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(required, ["sources", "found", "gate", "answer", "stage"]);
        assert!(!ask_stage_text().is_empty());
        assert!(!dont_know_text().is_empty());
        assert!(!acknowledgement_text().is_empty());
    }

    #[test]
    fn renders_placeholders_once() {
        let out = render("a {{x}} b {{y}} {{z}}", &[("x", "{{y}}"), ("y", "2")]);
        assert_eq!(out, "a {{y}} b 2 {{z}}");
    }

    #[test]
    fn builds_the_user_message() {
        let excerpts = vec![
            Excerpt {
                source: "terraria".into(),
                page: "Terra Blade".into(),
                heading: None,
                text: "The Terra Blade is a sword.".into(),
                kind: ExcerptKind::Page,
                score: 2.0,
            },
            Excerpt {
                source: "terraria".into(),
                page: "Terra Blade".into(),
                heading: None,
                text: "Terra Blade: Broken Hero Sword (1) @ Mythril Anvil".into(),
                kind: ExcerptKind::Recipe,
                score: 1.0,
            },
        ];
        let stage = Stage {
            label: "Hardmode".into(),
        };
        let req = build_request(
            "How do I craft the Terra Blade?",
            QuestionKind::Recipe,
            &excerpts,
            &[],
            Some(&stage),
            2048,
        )
        .unwrap();
        let msg = &req.messages[0].content;
        assert!(msg.contains("<question_kind>recipe</question_kind>"));
        assert!(msg.contains("<saved_stage>Hardmode</saved_stage>"));
        assert!(msg.contains("<excerpt id=\"1\" page=\"Terra Blade\" section=\"Introduction\">"));
        assert!(msg.contains("<excerpt id=\"2\" page=\"Terra Blade\" section=\"Recipes\">"));
        assert!(msg.contains("<recent_exchanges>\n(none)\n</recent_exchanges>"));
        assert!(msg.ends_with("<question>How do I craft the Terra Blade?</question>"));
        assert_eq!(req.max_tokens, 2048);
        assert!(req.schema.is_some());
    }

    #[test]
    fn parses_replies() {
        let ok = ClaudeResponse {
            text: r#"{"sources":[1],"found":true,"gate":"Hardmode","answer":"x","stage":null}"#
                .into(),
            stop_reason: Some("end_turn".into()),
        };
        let r = parse_reply(&ok).unwrap();
        assert_eq!(r.sources, [1]);
        assert!(r.found);
        assert_eq!(r.gate.as_deref(), Some("Hardmode"));

        let fenced = ClaudeResponse {
            text: "```json\n{\"found\":false}\n```".into(),
            stop_reason: None,
        };
        assert!(!parse_reply(&fenced).unwrap().found);

        let refusal = ClaudeResponse {
            text: String::new(),
            stop_reason: Some("refusal".into()),
        };
        assert_eq!(parse_reply(&refusal).unwrap(), Reply::default());

        let cut = ClaudeResponse {
            text: "{\"answer\":\"Makes".into(),
            stop_reason: Some("max_tokens".into()),
        };
        assert!(parse_reply(&cut).is_err());
        let junk = ClaudeResponse {
            text: "Sure! Here you go".into(),
            stop_reason: Some("end_turn".into()),
        };
        assert!(parse_reply(&junk).is_err());
    }
}
