use serde::{Deserialize, Serialize};

/// Sample rate Whisper expects. Recorders hand over mono `f32` audio at this rate.
pub const WHISPER_SAMPLE_RATE: u32 = 16_000;

/// Recorded microphone audio: mono `f32` samples in `[-1.0, 1.0]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioClip {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

impl AudioClip {
    pub fn duration_ms(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        self.samples.len() as u64 * 1000 / u64::from(self.sample_rate)
    }
}

/// A piece of wiki text handed to Claude as evidence for an answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Excerpt {
    /// Wiki the text came from (`pages.source`), e.g. "terraria".
    pub source: String,
    /// Page title, e.g. "Terra Blade".
    pub page: String,
    /// Section heading; `None` for the lead text or for a recipe excerpt.
    pub heading: Option<String>,
    /// Plain text. For recipes, a compact rendering such as
    /// "Terra Blade: True Night's Edge (1), True Excalibur (1), Broken Hero Sword (1) @ Mythril Anvil or Orichalcum Anvil".
    pub text: String,
    pub kind: ExcerptKind,
    /// Retrieval score, higher is better. Only comparable within one retrieval call.
    pub score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcerptKind {
    /// A section of a page that matched by title or alias.
    Page,
    /// A recipe row.
    Recipe,
    /// A section found by full-text search.
    Search,
}

/// What kind of question was asked. The answer crate sets this; it decides the answer length
/// (recipes: ingredients and station only; guides and "what next" may be longer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    /// "How do I craft X" — ingredients and station only.
    Recipe,
    /// A short factual question: where to find, what drops, stats, etc.
    Fact,
    /// "How do I beat / prepare for X" — may be several lines.
    Guide,
    /// "What should I do next" — uses the saved stage.
    WhatNext,
    /// Anything else, including statements such as "I just beat Skeletron".
    Other,
}

/// The player's game progress as they described it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage {
    /// Short label in the same style as answer gates, e.g. "Pre-Hardmode, post-Skeletron".
    pub label: String,
}

/// A reply ready for the overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    /// The question as heard / typed. Shown above the answer.
    pub question: String,
    /// The answer text, short and without preamble.
    pub text: String,
    pub kind: QuestionKind,
    /// Progression gate of the thing asked about, e.g. "Hardmode, post-Plantera".
    pub gate: Option<String>,
    /// `false` when the wiki excerpts did not cover the question ("I don't know").
    pub found: bool,
    /// Titles of the pages the answer was based on.
    pub sources: Vec<String>,
    /// `true` when served from the answer cache without an API call.
    pub from_cache: bool,
    /// A stage the user mentioned in this question, already saved by the answerer.
    pub stage_update: Option<Stage>,
}

/// A crafting recipe as shown on the wiki.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    pub result: String,
    pub result_amount: u32,
    pub ingredients: Vec<Ingredient>,
    /// Crafting station as written on the wiki, e.g. "Mythril Anvil or Orichalcum Anvil",
    /// "Work Bench and Chair", or "By Hand".
    pub station: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ingredient {
    pub name: String,
    pub amount: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_duration() {
        let clip = AudioClip {
            samples: vec![0.0; 24_000],
            sample_rate: WHISPER_SAMPLE_RATE,
        };
        assert_eq!(clip.duration_ms(), 1_500);
        assert_eq!(AudioClip::default().duration_ms(), 0);
    }
}
