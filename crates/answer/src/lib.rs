//! Question answering for WikiHelp (PLAN steps 6–8).
//!
//! - [`WikiRetriever`] finds wiki excerpts for a question: names (titles, aliases, misheard
//!   spellings), recipe rows for crafting questions, then full-text search.
//! - [`HttpClaude`] sends the question and excerpts to a Haiku-class Claude model behind the
//!   [`ClaudeClient`] trait; [`fake::FakeClaude`] stands in for it in tests.
//! - [`WikiAnswerer`] is the app's [`Answerer`](wikihelp_core::Answerer): answer cache,
//!   follow-up memory, saved stage, and the Claude call.
//!
//! Prompts live in `crates/answer/prompts/` (see [`prompt`]).
//!
//! Try a typed question from the command line (needs `ANTHROPIC_API_KEY`; each question is
//! one paid API call):
//!
//! ```text
//! cargo run -p answer --example ask -- "how do I craft the terra blade"
//! cargo run -p answer --example ask -- --retrieve-only "where do I find hermes boots"
//! ```

pub mod answerer;
pub mod claude;
pub mod fake;
mod memory;
mod names;
pub mod prompt;
pub mod retrieval;
pub mod stage;
#[cfg(test)]
mod test_db;
pub mod text;

pub use answerer::{AnswererConfig, WikiAnswerer};
pub use claude::{
    API_KEY_ENV, ChatMessage, ClaudeClient, ClaudeConfig, ClaudeRequest, ClaudeResponse,
    HttpClaude, Role,
};
pub use retrieval::{RetrievalOptions, WikiRetriever};
pub use stage::StageStore;
pub use text::{classify, follow_up_query};
