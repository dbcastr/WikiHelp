//! The answerer: cache, retrieval, follow-up memory, saved stage and the Claude call
//! (PLAN steps 7 and 8). This is what the app calls through [`Answerer`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use wikihelp_core::{
    Answer, Answerer, Error, Excerpt, ExcerptKind, QuestionKind, Result, Retriever, Stage,
};

use crate::claude::{ClaudeClient, ClaudeConfig, HttpClaude};
use crate::memory::{AnswerCache, Cached, Exchange, Memory};
use crate::prompt;
use crate::retrieval::WikiRetriever;
use crate::stage::StageStore;
use crate::text::{self, FollowUp};

/// Tuning for [`WikiAnswerer`].
#[derive(Debug, Clone)]
pub struct AnswererConfig {
    /// Excerpts sent to Claude per question.
    pub excerpt_limit: usize,
    /// Exchanges remembered for follow-ups.
    pub memory_turns: usize,
    /// How long an exchange is remembered.
    pub memory_window: Duration,
    /// Standalone questions kept in the answer cache.
    pub cache_size: usize,
    /// `max_tokens` for each Claude request (thinking counts toward it).
    pub max_tokens: u32,
}

impl Default for AnswererConfig {
    fn default() -> Self {
        Self {
            excerpt_limit: 6,
            memory_turns: 3,
            memory_window: Duration::from_secs(5 * 60),
            cache_size: 20,
            // Room for adaptive thinking plus the reply, so a long think is not cut off.
            max_tokens: 4096,
        }
    }
}

struct State {
    memory: Memory,
    cache: AnswerCache,
    /// "What next" with no saved stage has already asked for the stage once.
    asked_for_stage: bool,
}

/// The [`Answerer`] the app uses.
///
/// Flow for one question:
/// 1. A plain acknowledgement ("thanks") gets a fixed reply, with no API call.
/// 2. Classify it and retrieve excerpts; decide whether it follows up the previous exchange.
/// 3. "What next" with no saved stage asks for the stage instead, once per session.
/// 4. A standalone question already in the cache is answered from there (no API call).
/// 5. Otherwise send question, excerpts and saved stage (plus the recent exchanges, for a
///    follow-up) to Claude; save any stage the player mentioned; remember the exchange; cache
///    standalone answers. Standalone answers never see the recent exchanges, so a cached one
///    does not depend on what was asked before it.
pub struct WikiAnswerer {
    retriever: Arc<dyn Retriever>,
    claude: Arc<dyn ClaudeClient>,
    stage: StageStore,
    config: AnswererConfig,
    state: Mutex<State>,
}

impl WikiAnswerer {
    /// Builds an answerer. The saved stage is read from and written to `stage_file`.
    ///
    /// To change the Claude key later, keep your own `Arc<HttpClaude>` and call
    /// [`HttpClaude::set_api_key`] on it.
    pub fn new(
        retriever: Arc<dyn Retriever>,
        claude: Arc<dyn ClaudeClient>,
        stage_file: impl Into<PathBuf>,
        config: AnswererConfig,
    ) -> Result<Self> {
        let state = State {
            memory: Memory::new(config.memory_turns, config.memory_window),
            cache: AnswerCache::new(config.cache_size),
            asked_for_stage: false,
        };
        Ok(Self {
            retriever,
            claude,
            stage: StageStore::open(stage_file)?,
            config,
            state: Mutex::new(state),
        })
    }

    /// The usual setup: the wiki database at `database`, Claude over HTTPS with `api_key`
    /// (`None` makes questions fail with `Error::MissingKey`), default tuning.
    pub fn open(
        database: &Path,
        stage_file: impl Into<PathBuf>,
        api_key: Option<String>,
    ) -> Result<Self> {
        let retriever = Arc::new(WikiRetriever::open(database)?);
        let claude = Arc::new(HttpClaude::new(ClaudeConfig::default(), api_key)?);
        Self::new(retriever, claude, stage_file, AnswererConfig::default())
    }

    /// Forgets recent exchanges, so the next question stands alone.
    pub fn clear_memory(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.memory.clear();
        }
    }

    /// Empties the answer cache (e.g. after the wiki database changes).
    pub fn clear_cache(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.cache.clear();
        }
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| Error::Other("answerer state lock poisoned".into()))
    }

    /// Runs retrieval on a blocking thread (SQLite work).
    async fn retrieve(&self, query: String) -> Result<Vec<Excerpt>> {
        let retriever = Arc::clone(&self.retriever);
        let limit = self.config.excerpt_limit;
        tokio::task::spawn_blocking(move || retriever.retrieve(&query, limit))
            .await
            .map_err(|e| Error::Other(format!("retrieval stopped: {e}")))?
    }

    /// Adds one excerpt about the previous topic, after all the named pages' excerpts, for
    /// a follow-up that names a page and also says "it": "can I craft it with hellstone
    /// bars?" after a Molten Pickaxe question gets the Molten Pickaxe recipe; "what does it
    /// drop besides souls of might?" after a Destroyer question gets the Destroyer's lead.
    async fn add_topic_excerpt(
        &self,
        excerpts: &mut Vec<Excerpt>,
        topic: &str,
        kind: QuestionKind,
    ) -> Result<()> {
        let recipe = kind == QuestionKind::Recipe;
        let hint = if recipe { text::kind_hint(kind) } else { "" };
        let found = self
            .retrieve(text::follow_up_query(topic, hint, ""))
            .await?;
        let pick = if recipe {
            found
                .iter()
                .find(|e| e.kind == ExcerptKind::Recipe)
                .or(found.first())
        } else {
            found.first()
        };
        let Some(pick) = pick.cloned() else {
            return Ok(());
        };
        if excerpts
            .iter()
            .any(|e| e.page == pick.page && e.text == pick.text)
        {
            return Ok(());
        }
        // After every excerpt of the pages the question names (including their strategy
        // guides), before the full-text hits.
        let at = excerpts
            .iter()
            .rposition(|e| matches!(e.kind, ExcerptKind::Page | ExcerptKind::Recipe))
            .map_or(0, |i| i + 1);
        excerpts.insert(at, pick);
        excerpts.truncate(self.config.excerpt_limit.max(at + 1));
        Ok(())
    }

    fn serve_cached(&self, question: String, hit: Cached) -> Answer {
        let mut answer = hit.answer;
        answer.question.clone_from(&question);
        answer.from_cache = true;
        if answer.stage_update.is_some() {
            if self.stage.get().is_none() {
                // The player said it again after a reset: save it again.
                let _ = self.stage.set(answer.stage_update.clone());
            } else {
                // A newer stage is saved; an old statement must not replace it.
                answer.stage_update = None;
            }
        }
        if let Ok(mut st) = self.state.lock() {
            st.memory.push(Exchange {
                at: Instant::now(),
                question,
                answer: answer.text.clone(),
                kind: answer.kind,
                topic: hit.topic,
                stage_prompt: false,
            });
        }
        answer
    }
}

#[async_trait]
impl Answerer for WikiAnswerer {
    async fn ask(&self, question: &str) -> Result<Answer> {
        let question = question.trim().to_owned();
        if question.is_empty() {
            return Err(Error::Other("the question is empty".into()));
        }

        // 1. "Thanks": nothing to look up. Not remembered, so a follow-up after it still
        // refers to the answer before.
        if text::is_acknowledgement(&question) {
            return Ok(Answer {
                question,
                text: prompt::acknowledgement_text().to_owned(),
                kind: QuestionKind::Other,
                gate: None,
                found: true,
                sources: Vec::new(),
                from_cache: false,
                stage_update: None,
            });
        }

        let saved_stage = self.stage.get();
        let (recent, asked_for_stage) = {
            let mut st = self.state()?;
            st.memory.prune(Instant::now());
            (st.memory.recent(), st.asked_for_stage)
        };
        let last = recent.last().cloned();

        // 2. Kind, excerpts, follow-up or not.
        let classified = text::classify_detail(&question);
        let plain = self.retrieve(question.clone()).await?;
        let has_entity = plain
            .iter()
            .any(|e| matches!(e.kind, ExcerptKind::Page | ExcerptKind::Recipe));
        let mut follow = FollowUp::default();
        let mut stage_reply = false;
        if let Some(last) = &last {
            if last.stage_prompt && !classified.is_question {
                // The player is answering "how far are you?".
                stage_reply = true;
                follow = FollowUp {
                    is: true,
                    add_topic: true,
                    topic_excerpt: false,
                };
            } else {
                follow = text::follow_up(&question, &classified, has_entity);
            }
        }
        // "Make" counts as a recipe question only if a recipe turns up. A follow-up that adds
        // the previous topic decides after that retrieval instead.
        let mut classified = classified;
        if !follow.add_topic {
            classified = classified.resolve(has_recipe(&plain));
        }
        let kind_of = |c: &text::Classified| match &last {
            _ if stage_reply => QuestionKind::WhatNext,
            Some(last) if follow.is && !c.specific => last.kind,
            _ => c.kind,
        };
        let mut kind = kind_of(&classified);
        let hint = if kind == classified.kind {
            ""
        } else {
            text::kind_hint(kind)
        };

        // 3. "What next" with no stage: ask for it, once. Before the cache, so a reset stage
        // is asked for again rather than answered from an older reply.
        if kind == QuestionKind::WhatNext
            && saved_stage.is_none()
            && !asked_for_stage
            && !follow.is
            && !text::mentions_progress(&question)
        {
            let answer = Answer {
                question: question.clone(),
                text: prompt::ask_stage_text().to_owned(),
                kind,
                gate: None,
                found: true,
                sources: Vec::new(),
                from_cache: false,
                stage_update: None,
            };
            let mut st = self.state()?;
            st.asked_for_stage = true;
            st.memory.push(Exchange {
                at: Instant::now(),
                question,
                answer: answer.text.clone(),
                kind,
                topic: String::new(),
                stage_prompt: true,
            });
            return Ok(answer);
        }

        // 4. Standalone questions can come from the cache.
        let cache_key =
            (!follow.is).then(|| text::cache_key(&question, kind, saved_stage.as_ref()));
        if let Some(key) = &cache_key {
            let hit = self.state()?.cache.get(key);
            if let Some(hit) = hit {
                return Ok(self.serve_cached(question, hit));
            }
        }

        // 5. Ask Claude.
        let topic = match &last {
            Some(last) if follow.add_topic => last.topic.as_str(),
            _ => "",
        };
        let mut query = text::follow_up_query(&question, hint, topic);
        if kind == QuestionKind::WhatNext
            && let Some(stage) = &saved_stage
        {
            query.push(' ');
            query.push_str(&stage.label);
        }
        let mut excerpts = if query == question {
            plain
        } else {
            self.retrieve(query).await?
        };
        if classified.weak_recipe {
            classified = classified.resolve(has_recipe(&excerpts));
            kind = kind_of(&classified);
        }
        if follow.topic_excerpt
            && let Some(last) = &last
            && !last.topic.is_empty()
        {
            self.add_topic_excerpt(&mut excerpts, &last.topic, kind)
                .await?;
        }

        // Only a follow-up needs the recent exchanges; leaving them out of standalone
        // questions keeps their cached answers independent of what came before.
        let recent: &[Exchange] = if follow.is { &recent } else { &[] };
        let request = prompt::build_request(
            &question,
            kind,
            &excerpts,
            recent,
            saved_stage.as_ref(),
            self.config.max_tokens,
        )?;
        let response = self.claude.send(&request).await?;
        let reply = prompt::parse_reply(&response)?;

        let found = reply.found && !reply.answer.trim().is_empty();
        let cited = cited_pages(&reply.sources, &excerpts);
        let sources = if !found {
            Vec::new()
        } else if cited.is_empty() {
            unique_pages(excerpts.iter())
        } else {
            cited.clone()
        };
        let stage_update = reply
            .stage
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|label| Stage { label });
        if let Some(stage) = &stage_update {
            // A failed write still keeps the stage for this session; the answer matters more.
            let _ = self.stage.set(Some(stage.clone()));
        }
        let answer = Answer {
            question: question.clone(),
            text: if found {
                reply.answer.trim().to_owned()
            } else {
                prompt::dont_know_text().to_owned()
            },
            kind,
            gate: reply
                .gate
                .filter(|_| found)
                .map(|g| g.trim().to_owned())
                .filter(|g| !g.is_empty()),
            found,
            sources,
            from_cache: false,
            stage_update,
        };

        let fallback = match (&last, follow.is) {
            (Some(last), true) if !last.topic.is_empty() => last.topic.clone(),
            _ => question.clone(),
        };
        let topic = topic_of(&cited, &excerpts, fallback);
        let mut st = self.state()?;
        st.memory.push(Exchange {
            at: Instant::now(),
            question,
            answer: answer.text.clone(),
            kind,
            topic: topic.clone(),
            stage_prompt: false,
        });
        if let Some(key) = cache_key {
            st.cache.put(
                key,
                Cached {
                    answer: answer.clone(),
                    topic,
                },
            );
        }
        Ok(answer)
    }

    fn stage(&self) -> Option<Stage> {
        self.stage.get()
    }

    fn set_stage(&self, stage: Option<Stage>) -> Result<()> {
        if stage.is_none()
            && let Ok(mut st) = self.state.lock()
        {
            // After a reset, "what next" may ask for the stage again.
            st.asked_for_stage = false;
        }
        self.stage.set(stage)
    }
}

fn has_recipe(excerpts: &[Excerpt]) -> bool {
    excerpts.iter().any(|e| e.kind == ExcerptKind::Recipe)
}

/// Page titles of the excerpts Claude cited (1-based ids), in citation order, no repeats.
fn cited_pages(ids: &[i64], excerpts: &[Excerpt]) -> Vec<String> {
    let picked = ids.iter().filter_map(|&id| {
        usize::try_from(id)
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| excerpts.get(i))
    });
    unique_pages(picked)
}

fn unique_pages<'a>(excerpts: impl Iterator<Item = &'a Excerpt>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in excerpts {
        if !out.contains(&e.page) {
            out.push(e.page.clone());
        }
    }
    out
}

/// What an exchange was about, for the next follow-up's retrieval: the pages Claude cited,
/// else the pages the question named, else `fallback`.
fn topic_of(cited: &[String], excerpts: &[Excerpt], fallback: String) -> String {
    let named = unique_pages(
        excerpts
            .iter()
            .filter(|e| matches!(e.kind, ExcerptKind::Page | ExcerptKind::Recipe)),
    );
    let pages = if cited.is_empty() { &named } else { cited };
    if pages.is_empty() {
        fallback
    } else {
        pages.iter().take(2).cloned().collect::<Vec<_>>().join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeClaude;
    use crate::retrieval::RetrievalOptions;
    use crate::stage::tests::temp_dir;
    use crate::test_db;

    struct Setup {
        answerer: WikiAnswerer,
        fake: Arc<FakeClaude>,
        dir: PathBuf,
    }

    impl Setup {
        fn new(name: &str) -> Self {
            Self::with(name, AnswererConfig::default())
        }

        fn with(name: &str, config: AnswererConfig) -> Self {
            let dir = temp_dir(name);
            let retriever = Arc::new(
                WikiRetriever::from_connection(test_db::build(), RetrievalOptions::default())
                    .unwrap(),
            );
            let fake = Arc::new(FakeClaude::new());
            let answerer =
                WikiAnswerer::new(retriever, fake.clone(), dir.join("stage.json"), config).unwrap();
            Self {
                answerer,
                fake,
                dir,
            }
        }

        fn message(&self) -> String {
            self.fake.last_message().unwrap()
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const RECIPE: &str =
        "1 True Night's Edge, 1 Broken Hero Sword at a Mythril Anvil or Orichalcum Anvil";

    #[tokio::test]
    async fn answers_a_recipe_question() {
        let s = Setup::new("recipe");
        s.fake
            .push_reply(RECIPE, true, Some("Hardmode"), None, &[2]);
        let a = s
            .answerer
            .ask("  How do I craft the Terra Blade? ")
            .await
            .unwrap();
        assert_eq!(a.question, "How do I craft the Terra Blade?");
        assert_eq!(a.text, RECIPE);
        assert_eq!(a.kind, QuestionKind::Recipe);
        assert_eq!(a.gate.as_deref(), Some("Hardmode"));
        assert!(a.found);
        assert_eq!(a.sources, ["Terra Blade"]);
        assert!(!a.from_cache);
        assert_eq!(a.stage_update, None);

        let req = &s.fake.requests()[0];
        assert_eq!(req.system, prompt::SYSTEM_PROMPT.trim());
        assert!(req.schema.is_some());
        let msg = s.message();
        assert!(msg.contains("<question_kind>recipe</question_kind>"));
        assert!(msg.contains(
            "Terra Blade: True Night's Edge (1), Broken Hero Sword (1) @ Mythril Anvil or Orichalcum Anvil"
        ));
        assert!(msg.contains("<saved_stage>unknown</saved_stage>"));
    }

    #[tokio::test]
    async fn says_it_does_not_know_when_excerpts_miss() {
        let s = Setup::new("dont-know");
        s.fake.push_reply(
            "Probably in the jungle.",
            false,
            Some("Hardmode"),
            None,
            &[1],
        );
        let a = s.answerer.ask("where do I find a frog?").await.unwrap();
        assert!(!a.found);
        assert_eq!(a.text, prompt::dont_know_text());
        assert_eq!(a.gate, None);
        assert!(a.sources.is_empty());

        s.fake.push_refusal();
        let a = s.answerer.ask("how do I install mods?").await.unwrap();
        assert!(!a.found);
        assert_eq!(a.text, prompt::dont_know_text());
    }

    #[tokio::test]
    async fn repeated_question_comes_from_the_cache() {
        let s = Setup::new("cache");
        s.fake.push_reply(RECIPE, true, None, None, &[2]);
        let first = s
            .answerer
            .ask("How do I craft the Terra Blade?")
            .await
            .unwrap();
        let again = s.answerer.ask("how do i craft terra blade").await.unwrap();
        assert_eq!(s.fake.calls(), 1);
        assert!(again.from_cache);
        assert_eq!(again.question, "how do i craft terra blade");
        assert_eq!(again.text, first.text);
        assert_eq!(again.sources, first.sources);
    }

    #[tokio::test]
    async fn follow_up_uses_the_previous_topic_and_is_not_cached() {
        let s = Setup::new("follow-up");
        s.fake.push_reply(
            "An accessory that lets you run fast.",
            true,
            None,
            None,
            &[1],
        );
        s.fake.push_reply(
            "In Wooden Chests and Gold Chests underground.",
            true,
            None,
            None,
            &[2],
        );
        s.fake.push_reply(
            "In Wooden Chests and Gold Chests underground.",
            true,
            None,
            None,
            &[2],
        );

        s.answerer.ask("What are Hermes Boots?").await.unwrap();
        let a = s.answerer.ask("where do I find that?").await.unwrap();
        assert_eq!(a.kind, QuestionKind::Fact);
        assert_eq!(a.sources, ["Hermes Boots"]);
        let msg = s.message();
        assert!(
            msg.contains("page=\"Hermes Boots\" section=\"Obtaining\""),
            "{msg}"
        );
        assert!(msg.contains("Player: What are Hermes Boots?\nYou: An accessory"));
        assert!(msg.ends_with("<question>where do I find that?</question>"));

        let again = s.answerer.ask("where do I find that?").await.unwrap();
        assert!(!again.from_cache);
        assert_eq!(s.fake.calls(), 3);
    }

    #[tokio::test]
    async fn follow_up_inherits_the_question_kind() {
        let s = Setup::new("inherit");
        s.fake
            .push_reply("- Destroy the hands first.", true, None, None, &[1]);
        s.fake
            .push_reply("- Fight it in an arena.", true, None, None, &[1]);
        s.answerer.ask("how do I beat skeletron").await.unwrap();
        let a = s
            .answerer
            .ask("what about the eye of cthulhu?")
            .await
            .unwrap();
        assert_eq!(a.kind, QuestionKind::Guide);
        let msg = s.message();
        assert!(msg.contains("<question_kind>guide</question_kind>"));
        assert!(msg.contains("page=\"Eye of Cthulhu\""));
    }

    #[tokio::test]
    async fn memory_expires() {
        let config = AnswererConfig {
            memory_window: Duration::ZERO,
            ..AnswererConfig::default()
        };
        let s = Setup::with("expire", config);
        s.fake.push_reply("An accessory.", true, None, None, &[1]);
        s.fake.push_reply("", false, None, None, &[]);
        s.answerer.ask("What are Hermes Boots?").await.unwrap();
        let a = s.answerer.ask("where do I find that?").await.unwrap();
        assert!(!a.found);
        let msg = s.message();
        assert!(
            msg.contains("<recent_exchanges>\n(none)\n</recent_exchanges>"),
            "{msg}"
        );
        assert!(!msg.contains("Hermes Boots"));
    }

    #[tokio::test]
    async fn saves_the_stage_the_player_mentions() {
        let s = Setup::new("stage");
        let label = "Pre-Hardmode, post-Skeletron";
        s.fake.push_reply(
            "Got it: Pre-Hardmode, post-Skeletron.",
            true,
            None,
            Some(label),
            &[],
        );
        let a = s.answerer.ask("I just beat Skeletron").await.unwrap();
        assert_eq!(a.kind, QuestionKind::Other);
        assert_eq!(a.stage_update.as_ref().unwrap().label, label);
        assert_eq!(s.answerer.stage().unwrap().label, label);
        let reloaded = StageStore::open(s.dir.join("stage.json")).unwrap();
        assert_eq!(reloaded.get().unwrap().label, label);

        // The same statement again comes from the cache and saves the stage again.
        s.answerer.set_stage(None).unwrap();
        assert_eq!(s.answerer.stage(), None);
        let again = s.answerer.ask("I just beat Skeletron").await.unwrap();
        assert!(again.from_cache);
        assert_eq!(s.answerer.stage().unwrap().label, label);
        assert_eq!(s.fake.calls(), 1);
    }

    #[tokio::test]
    async fn what_next_asks_for_the_stage_once() {
        let s = Setup::new("ask-once");
        let a = s.answerer.ask("What should I do next?").await.unwrap();
        assert_eq!(a.kind, QuestionKind::WhatNext);
        assert_eq!(a.text, prompt::ask_stage_text());
        assert_eq!(s.fake.calls(), 0);

        // Asked again without giving a stage: answered in general, not asked twice.
        s.fake
            .push_reply("- Build a house.", true, None, None, &[1]);
        let a = s.answerer.ask("what should I do next?").await.unwrap();
        assert_eq!(a.text, "- Build a house.");
        assert_eq!(s.fake.calls(), 1);
    }

    #[tokio::test]
    async fn reply_to_the_stage_question_gets_next_steps() {
        let s = Setup::new("stage-reply");
        s.answerer.ask("What should I do next?").await.unwrap();
        let label = "Pre-Hardmode, post-Skeletron";
        s.fake
            .push_reply("- Summon the Wall of Flesh.", true, None, Some(label), &[1]);
        let a = s.answerer.ask("I just beat Skeletron").await.unwrap();
        assert_eq!(a.kind, QuestionKind::WhatNext);
        assert_eq!(a.stage_update.unwrap().label, label);
        let msg = s.message();
        assert!(msg.contains("<question_kind>what_next</question_kind>"));
        assert!(msg.contains(&format!(
            "Player: What should I do next?\nYou: {}",
            prompt::ask_stage_text()
        )));
        assert!(msg.contains("page=\"Guide:Walkthrough\""));
    }

    #[tokio::test]
    async fn what_next_uses_the_saved_stage() {
        let s = Setup::new("what-next");
        s.answerer
            .set_stage(Some(Stage {
                label: "Pre-Hardmode, post-Skeletron".into(),
            }))
            .unwrap();
        s.fake
            .push_reply("- Summon the Wall of Flesh.", true, None, None, &[1, 2]);
        let a = s.answerer.ask("What should I do next?").await.unwrap();
        assert_eq!(a.kind, QuestionKind::WhatNext);
        assert_eq!(a.sources, ["Guide:Walkthrough"]);
        let msg = s.message();
        assert!(msg.contains("<saved_stage>Pre-Hardmode, post-Skeletron</saved_stage>"));
        assert!(
            msg.contains("page=\"Guide:Walkthrough\" section=\"Skeletron\""),
            "{msg}"
        );
        assert!(msg.contains("page=\"Guide:Walkthrough\" section=\"Wall of Flesh\""));
    }

    #[tokio::test]
    async fn errors_pass_through_and_are_not_cached() {
        let s = Setup::new("errors");
        s.fake.push_error(Error::Offline("no network".into()));
        let err = s
            .answerer
            .ask("How do I craft the Terra Blade?")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Offline(_)));

        s.fake.push_reply(RECIPE, true, None, None, &[2]);
        let a = s
            .answerer
            .ask("How do I craft the Terra Blade?")
            .await
            .unwrap();
        assert!(!a.from_cache);
        assert_eq!(s.fake.calls(), 2);

        s.fake.push_text("Sure! The Terra Blade is crafted from...");
        let err = s
            .answerer
            .ask("how do I craft the zenith")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Other(_)), "{err:?}");

        assert!(s.answerer.ask("   ").await.is_err());
    }

    /// Item 1: "where do I find the ingredients?" depends on the question before it, so it is
    /// never cached and never answered from an earlier context; standalone questions are sent
    /// without the recent exchanges.
    #[tokio::test]
    async fn context_dependent_questions_are_not_served_from_the_cache() {
        let s = Setup::new("item1");
        for reply in [
            "1 True Night's Edge ...",
            "In chests.",
            "1 Gel, 1 Wood",
            "Gel from slimes.",
        ] {
            s.fake.push_reply(reply, true, None, None, &[1]);
        }
        s.answerer
            .ask("how do I craft the terra blade")
            .await
            .unwrap();
        let first = s
            .answerer
            .ask("where do I find the ingredients?")
            .await
            .unwrap();
        assert!(!first.from_cache);
        assert!(
            s.message()
                .contains("Player: how do I craft the terra blade")
        );

        s.answerer.ask("how do you craft torches").await.unwrap();
        // A standalone question goes without the recent exchanges.
        assert!(
            s.message()
                .contains("<recent_exchanges>\n(none)\n</recent_exchanges>")
        );

        let second = s
            .answerer
            .ask("where do I find the ingredients?")
            .await
            .unwrap();
        assert!(!second.from_cache);
        assert_eq!(second.text, "Gel from slimes.");
        assert_eq!(s.fake.calls(), 4);
        let msg = s.message();
        assert!(msg.contains("Player: how do you craft torches"), "{msg}");
        assert!(msg.contains("page=\"Torches\""), "{msg}");
    }

    /// Item 3: a question that names its own page leads with that page. If it also says "it",
    /// the previous topic adds at most one excerpt, after the named page's (round 2, item 2).
    #[tokio::test]
    async fn own_page_questions_keep_the_old_topic_out() {
        let s = Setup::new("item3");
        for _ in 0..3 {
            s.fake.push_reply("x", true, None, None, &[1]);
        }
        s.answerer.ask("what is the terra blade").await.unwrap();
        s.answerer
            .ask("how do I beat skeletron, it keeps killing me")
            .await
            .unwrap();
        let msg = s.message();
        assert!(
            msg.contains("<excerpt id=\"1\" page=\"Skeletron\""),
            "{msg}"
        );
        assert!(msg.matches("page=\"Terra Blade\"").count() <= 1, "{msg}");
        // Round 3, item 4: the old topic comes after all of Skeletron's excerpts, its
        // strategy guide included.
        let old = msg.find("page=\"Terra Blade\"").expect("old topic excerpt");
        let guide = msg
            .rfind("page=\"Guide:Skeletron strategies\"")
            .expect("strategy guide");
        assert!(old > guide, "{msg}");

        s.answerer
            .ask("So what drops the eye of cthulhu?")
            .await
            .unwrap();
        let msg = s.message();
        assert!(!msg.contains("page=\"Skeletron\""), "{msg}");
        assert!(msg.contains("<recent_exchanges>\n(none)\n</recent_exchanges>"));
    }

    /// Round 2, item 2: "can I craft it at a mythril anvil?" names the anvil but asks about
    /// the previous item, so that item's recipe comes along, once, after the anvil's excerpts.
    #[tokio::test]
    async fn it_with_a_named_page_keeps_one_excerpt_of_the_previous_topic() {
        let s = Setup::new("round2-item2");
        for _ in 0..4 {
            s.fake.push_reply("x", true, None, None, &[1]);
        }
        s.answerer
            .ask("how do I craft the terra blade")
            .await
            .unwrap();
        s.answerer
            .ask("can I craft it at a mythril anvil?")
            .await
            .unwrap();
        let msg = s.message();
        assert!(
            msg.contains("<excerpt id=\"1\" page=\"Hardmode Anvils\""),
            "{msg}"
        );
        assert_eq!(
            msg.matches("page=\"Terra Blade\" section=\"Recipes\"")
                .count(),
            1,
            "{msg}"
        );
        assert!(msg.contains(
            "Terra Blade: True Night's Edge (1), Broken Hero Sword (1) @ Mythril Anvil or Orichalcum Anvil"
        ));

        // A boss question, then "what does it drop besides ..." naming another page.
        s.answerer.ask("how do I beat skeletron").await.unwrap();
        s.answerer
            .ask("what does it drop besides hermes boots?")
            .await
            .unwrap();
        let msg = s.message();
        assert!(
            msg.contains("<excerpt id=\"1\" page=\"Hermes Boots\""),
            "{msg}"
        );
        assert_eq!(msg.matches("page=\"Skeletron\"").count(), 1, "{msg}");
    }

    /// Round 2, item 5: "make" counts a recipe only for the first thing named.
    #[tokio::test]
    async fn make_ignores_a_recipe_for_a_thing_named_later() {
        let s = Setup::new("round2-item5");
        s.fake.push_reply("x", true, None, None, &[1]);
        let a = s
            .answerer
            .ask("how do I make an arena with a broken hero sword")
            .await
            .unwrap();
        assert_eq!(a.kind, QuestionKind::Guide);
        assert!(
            !s.message().contains("section=\"Recipes\""),
            "{}",
            s.message()
        );
    }

    /// Item 4: "what should I fight X with" and "make an arena" are not "what next" or recipe
    /// questions; "make" with a recipe is.
    #[tokio::test]
    async fn misleading_phrasings_get_the_right_kind() {
        let s = Setup::new("item4");
        for _ in 0..3 {
            s.fake.push_reply("x", true, None, None, &[1]);
        }
        let a = s
            .answerer
            .ask("what should I fight the eye of cthulhu with?")
            .await
            .unwrap();
        assert_eq!(a.kind, QuestionKind::Guide);
        assert_eq!(s.fake.calls(), 1, "no stage question");

        let a = s
            .answerer
            .ask("how do I make an arena for the eye of cthulhu")
            .await
            .unwrap();
        assert_eq!(a.kind, QuestionKind::Guide);
        assert!(s.message().contains("<question_kind>guide</question_kind>"));

        let a = s.answerer.ask("how do you make torches").await.unwrap();
        assert_eq!(a.kind, QuestionKind::Recipe);
    }

    /// Item 6: a cached stage statement does not replace a newer saved stage.
    #[tokio::test]
    async fn cache_hit_keeps_a_newer_stage() {
        let s = Setup::new("item6");
        let old = "Pre-Hardmode, post-Skeletron";
        s.fake.push_reply("Got it.", true, None, Some(old), &[]);
        s.answerer.ask("I just beat Skeletron").await.unwrap();
        let newer = Stage {
            label: "Hardmode, post-Plantera".into(),
        };
        s.answerer.set_stage(Some(newer.clone())).unwrap();

        let again = s.answerer.ask("I just beat Skeletron").await.unwrap();
        assert!(again.from_cache);
        assert_eq!(again.stage_update, None);
        assert_eq!(s.answerer.stage(), Some(newer));
    }

    /// Item 7: after a stage reset, "what next" asks for the stage again instead of serving
    /// the answer cached while no stage was known.
    #[tokio::test]
    async fn stage_question_is_asked_again_after_a_reset() {
        let s = Setup::new("item7");
        let ask = prompt::ask_stage_text();
        assert_eq!(
            s.answerer.ask("what should I do next?").await.unwrap().text,
            ask
        );
        s.fake
            .push_reply("- Build a house.", true, None, None, &[1]);
        let general = s.answerer.ask("what should I do next?").await.unwrap();
        assert_eq!(general.text, "- Build a house.");

        s.answerer.set_stage(None).unwrap();
        let again = s.answerer.ask("what should I do next?").await.unwrap();
        assert_eq!(again.text, ask);
        assert!(!again.from_cache);
        assert_eq!(s.fake.calls(), 1);
    }

    /// Item 9: "thanks" is answered locally and does not break the follow-up after it.
    #[tokio::test]
    async fn acknowledgements_need_no_api_call() {
        let s = Setup::new("item9");
        s.fake.push_reply("An accessory.", true, None, None, &[1]);
        s.fake.push_reply("In chests.", true, None, None, &[2]);
        s.answerer.ask("What are Hermes Boots?").await.unwrap();

        let a = s.answerer.ask("thanks!").await.unwrap();
        assert_eq!(a.text, prompt::acknowledgement_text());
        assert_eq!(a.kind, QuestionKind::Other);
        assert_eq!(s.fake.calls(), 1);

        s.answerer.ask("where do I find them?").await.unwrap();
        assert!(
            s.message()
                .contains("page=\"Hermes Boots\" section=\"Obtaining\"")
        );
    }

    /// Step 14 review: a garbage stage.json must not stop the answerer from loading; it
    /// starts with no stage, keeps the file aside, and saves a new stage normally.
    #[tokio::test]
    async fn garbage_stage_file_does_not_stop_the_answerer() {
        let dir = temp_dir("garbage-stage");
        let path = dir.join("stage.json");
        std::fs::write(&path, [0xffu8, 0x00, 0x9c, b'{', 0x80]).unwrap();
        let retriever = Arc::new(
            WikiRetriever::from_connection(test_db::build(), RetrievalOptions::default()).unwrap(),
        );
        let fake = Arc::new(FakeClaude::new());
        let answerer =
            WikiAnswerer::new(retriever, fake.clone(), &path, AnswererConfig::default()).unwrap();
        assert_eq!(answerer.stage(), None);
        assert!(crate::stage::bad_path(&path).exists());

        let label = "Pre-Hardmode, post-Skeletron";
        fake.push_reply("Got it.", true, None, Some(label), &[]);
        let a = answerer.ask("I just beat Skeletron").await.unwrap();
        assert_eq!(a.stage_update.unwrap().label, label);
        assert_eq!(StageStore::open(&path).unwrap().get().unwrap().label, label);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_key_is_reported() {
        let dir = temp_dir("missing-key");
        let retriever = Arc::new(
            WikiRetriever::from_connection(test_db::build(), RetrievalOptions::default()).unwrap(),
        );
        let claude = Arc::new(HttpClaude::new(ClaudeConfig::default(), None).unwrap());
        let answerer = WikiAnswerer::new(
            retriever,
            claude,
            dir.join("stage.json"),
            AnswererConfig::default(),
        )
        .unwrap();
        let err = answerer
            .ask("How do I craft the Terra Blade?")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::MissingKey("Claude")), "{err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
